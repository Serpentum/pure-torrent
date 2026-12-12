use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use eframe::egui::{
    Align, Align2, Color32, FontId, Id, Layout, Rect, Response, Sense, Shadow, Stroke, StrokeKind,
    TextEdit, TextStyle, Ui, UiBuilder, Vec2, ViewportCommand, pos2,
};

use crate::engine::{
    DebugState, Engine, STATE_CHECKING, STATE_DOWNLOADING, STATE_ERROR, STATE_METADATA,
    STATE_PAUSED, STATE_SEEDING, Settings, Snapshot,
};
use crate::torrent::{TorrentMeta, parse_magnet};
use crate::ui::blur::BackdropBlur;
use crate::ui::theme::*;
use crate::ui::widgets::*;
use crate::ui::{eta_str, human_rate, human_size};

const OUTER_WIDTH: f32 = APP_WIDTH;
const OUTER_HEIGHT: f32 = APP_HEIGHT;
const APP_WIDTH: f32 = 1280.0;
const APP_HEIGHT: f32 = 820.0;
const TITLEBAR_HEIGHT: f32 = 64.0;
const SIDEBAR_WIDTH: f32 = 232.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Main,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    All,
    Downloading,
    Seeding,
    Paused,
    Errors,
}

impl Filter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "Все раздачи",
            Self::Downloading => "Загрузка",
            Self::Seeding => "Раздача",
            Self::Paused => "Пауза",
            Self::Errors => "Ошибки",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::All => Icon::List,
            Self::Downloading => Icon::Download,
            Self::Seeding => Icon::Upload,
            Self::Paused => Icon::Pause,
            Self::Errors => Icon::Warning,
        }
    }

    fn matches(self, snapshot: &Snapshot) -> bool {
        match self {
            Self::All => true,
            Self::Downloading => snapshot.state == STATE_DOWNLOADING,
            Self::Seeding => snapshot.state == STATE_SEEDING,
            Self::Paused => snapshot.paused || snapshot.state == STATE_PAUSED,
            Self::Errors => snapshot.state == STATE_ERROR,
        }
    }
}

#[derive(Debug)]
enum PendingInput {
    Torrent(PathBuf),
    Magnet(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortColumn {
    Name,
    Status,
    Speed,
    Peers,
    Eta,
}

#[derive(Clone, Copy)]
struct TableColumns {
    name: f32,
    status: f32,
    speed: f32,
    peers: f32,
    eta: f32,
    more: f32,
}

impl TableColumns {
    fn new(width: f32) -> Self {
        Self {
            name: 44.0,
            status: width - 570.0,
            speed: width - 384.0,
            peers: width - 224.0,
            eta: width - 128.0,
            more: width - 48.0,
        }
    }

    fn name_width(self) -> f32 {
        self.status - self.name - 16.0
    }

    fn track_width(self) -> f32 {
        self.status - 114.0
    }

    fn percent_x(self) -> f32 {
        self.status - 62.0
    }
}

#[derive(Debug, Default)]
struct FileNode {
    name: String,
    file_index: Option<usize>,
    size: u64,
    children: BTreeMap<String, FileNode>,
}

impl FileNode {
    fn insert(&mut self, parts: &[&str], index: usize, size: u64) {
        self.size += size;
        if parts.is_empty() {
            self.file_index = Some(index);
            return;
        }
        let child = self
            .children
            .entry(parts[0].into())
            .or_insert_with(|| FileNode {
                name: parts[0].into(),
                ..Default::default()
            });
        child.insert(&parts[1..], index, size);
    }

    fn indices(&self, out: &mut Vec<usize>) {
        if let Some(index) = self.file_index {
            out.push(index);
        }
        for child in self.children.values() {
            child.indices(out);
        }
    }
}

#[derive(Debug)]
struct AddDialog {
    path: PathBuf,
    title: String,
    files: Vec<(String, u64)>,
    roots: BTreeMap<String, FileNode>,
    selected: BTreeSet<usize>,
    drive: String,
    subdirectory: String,
    sequential: bool,
    start_now: bool,
    closing: bool,
}

impl AddDialog {
    fn new(path: PathBuf, meta: TorrentMeta, default_dir: &str) -> Self {
        let files: Vec<(String, u64)> = meta
            .files
            .iter()
            .map(|file| (file.path.clone(), file.length))
            .collect();
        let mut roots = BTreeMap::new();
        for (index, (path, size)) in files.iter().take(2000).enumerate() {
            let normalized = path.replace('\\', "/");
            let parts: Vec<&str> = normalized.split('/').collect();
            let mut root = FileNode::default();
            root.insert(&parts, index, *size);
            merge_node(&mut roots, root);
        }
        let (drive, subdirectory) = split_default_dir(default_dir);
        Self {
            path,
            title: meta.name.clone(),
            selected: (0..files.len()).collect(),
            files,
            roots,
            drive,
            subdirectory,
            sequential: false,
            start_now: true,
            closing: false,
        }
    }

    fn save_path(&self) -> PathBuf {
        let sub = self.subdirectory.trim().trim_matches(['/', '\\']);
        if sub.is_empty() {
            PathBuf::from(&self.drive)
        } else {
            PathBuf::from(&self.drive).join(sub)
        }
    }

    fn skipped_files(&self) -> Vec<usize> {
        let visible = self.files.len().min(2000);
        (0..visible)
            .filter(|index| !self.selected.contains(index))
            .collect()
    }

    fn selected_size(&self) -> u64 {
        self.files
            .iter()
            .enumerate()
            .filter(|(index, _)| self.selected.contains(index))
            .map(|(_, (_, size))| *size)
            .sum()
    }
}

#[derive(Debug)]
struct MagnetDialog {
    uri: String,
    drive: String,
    subdirectory: String,
    sequential: bool,
    start_now: bool,
    error: Option<String>,
    closing: bool,
}

impl MagnetDialog {
    fn new(uri: String, default_dir: &str) -> Self {
        let (drive, subdirectory) = split_default_dir(default_dir);
        Self {
            uri,
            drive,
            subdirectory,
            sequential: false,
            start_now: true,
            error: None,
            closing: false,
        }
    }

    fn save_path(&self) -> PathBuf {
        let sub = self.subdirectory.trim().trim_matches(['/', '\\']);
        if sub.is_empty() {
            PathBuf::from(&self.drive)
        } else {
            PathBuf::from(&self.drive).join(sub)
        }
    }
}

pub struct MainWindow {
    engine: Engine,
    snapshots: Vec<Snapshot>,
    debug: Vec<DebugState>,
    selected: HashSet<String>,
    visible_order: Vec<String>,
    selection_anchor: Option<String>,
    sort_column: SortColumn,
    sort_ascending: bool,
    pending_inputs: VecDeque<PendingInput>,
    screen: Screen,
    filter: Filter,
    add_dialog: Option<AddDialog>,
    settings_dialog: Option<Settings>,
    magnet_dialog: Option<MagnetDialog>,
    remove_dialog: Option<(Vec<String>, bool)>,
    remove_dialog_closing: bool,
    error_dialog: Option<String>,
    error_dialog_closing: bool,
    add_fade: f32,
    magnet_fade: f32,
    remove_fade: f32,
    error_fade: f32,
    modal_fade: f32,
    status: String,
    last_refresh: Instant,
    last_debug: Instant,
    started: Instant,
    smoke: bool,
    backdrop_blur: BackdropBlur,
}

impl MainWindow {
    pub fn new(engine: Engine, smoke: bool) -> Self {
        let now = Instant::now();
        Self {
            engine,
            snapshots: Vec::new(),
            debug: Vec::new(),
            selected: HashSet::new(),
            visible_order: Vec::new(),
            selection_anchor: None,
            sort_column: SortColumn::Name,
            sort_ascending: true,
            pending_inputs: VecDeque::new(),
            screen: Screen::Main,
            filter: Filter::All,
            add_dialog: None,
            settings_dialog: None,
            magnet_dialog: None,
            remove_dialog: None,
            remove_dialog_closing: false,
            error_dialog: None,
            error_dialog_closing: false,
            add_fade: 0.0,
            magnet_fade: 0.0,
            remove_fade: 0.0,
            error_fade: 0.0,
            modal_fade: 0.0,
            status: String::new(),
            last_refresh: now.checked_sub(Duration::from_secs(2)).unwrap_or(now),
            last_debug: now,
            started: now,
            smoke,
            backdrop_blur: BackdropBlur::default(),
        }
    }

    pub fn add_torrent_path(&mut self, path: PathBuf, interactive: bool) {
        if interactive {
            self.pending_inputs.push_back(PendingInput::Torrent(path));
            self.pump_inputs();
        } else {
            self.load_torrent(path, false);
        }
    }

    fn load_torrent(&mut self, path: PathBuf, interactive: bool) {
        let meta = match fs::read(&path)
            .map_err(|error| error.to_string())
            .and_then(|data| TorrentMeta::from_bytes(&data).map_err(|error| error.to_string()))
        {
            Ok(meta) => meta,
            Err(error) => {
                self.error_dialog = Some(format!("{}: {error}", path.display()));
                return;
            }
        };
        if interactive {
            self.add_dialog = Some(AddDialog::new(
                path,
                meta,
                &self.engine.settings().download_dir,
            ));
            return;
        }
        let name = meta.name.clone();
        match self.engine.add_torrent_file(&path, None, None) {
            Ok(_) => self.status = format!("Добавлено: {name}"),
            Err(error) => self.error_dialog = Some(error.to_string()),
        }
    }

    pub fn add_magnet_interactive(&mut self, uri: String, interactive: bool) {
        if interactive {
            self.pending_inputs.push_back(PendingInput::Magnet(uri));
            self.pump_inputs();
            return;
        }
        match parse_magnet(&uri) {
            Ok((Some(_), _, _)) => match self.engine.add_magnet(&uri, None, None) {
                Ok(_) => self.status = "Магнит добавлен".into(),
                Err(error) => self.error_dialog = Some(error.to_string()),
            },
            Ok((None, _, _)) => {}
            Err(_) => {}
        }
    }

    fn pump_inputs(&mut self) {
        if self.screen != Screen::Main
            || self.add_dialog.is_some()
            || self.magnet_dialog.is_some()
            || self.remove_dialog.is_some()
            || self.error_dialog.is_some()
        {
            return;
        }
        let Some(input) = self.pending_inputs.pop_front() else {
            return;
        };
        match input {
            PendingInput::Torrent(path) => self.load_torrent(path, true),
            PendingInput::Magnet(uri) => {
                self.magnet_dialog =
                    Some(MagnetDialog::new(uri, &self.engine.settings().download_dir));
            }
        }
    }

    fn refresh(&mut self) {
        self.snapshots = self.engine.snapshot();
        self.debug = self.engine.debug_states();
        self.selected
            .retain(|hash| self.snapshots.iter().any(|snapshot| &snapshot.hash == hash));
        if let Some(event) = self.engine.events().into_iter().last() {
            self.status = event;
        }
        self.last_refresh = Instant::now();
    }

    fn select_row(&mut self, hash: &str, modifiers: eframe::egui::Modifiers) {
        let range = if modifiers.shift {
            self.selection_anchor.as_ref().and_then(|anchor| {
                let start = self.visible_order.iter().position(|item| item == anchor)?;
                let end = self.visible_order.iter().position(|item| item == hash)?;
                Some((start.min(end), start.max(end)))
            })
        } else {
            None
        };
        if let Some((start, end)) = range {
            if !modifiers.ctrl {
                self.selected.clear();
            }
            for hash in &self.visible_order[start..=end] {
                self.selected.insert(hash.clone());
            }
            return;
        }
        if modifiers.ctrl {
            if !self.selected.remove(hash) {
                self.selected.insert(hash.to_owned());
            }
        } else {
            self.selected.clear();
            self.selected.insert(hash.to_owned());
        }
        self.selection_anchor = Some(hash.to_owned());
    }

    fn context_hashes(&self, hash: &str) -> Vec<String> {
        if self.selected.contains(hash) {
            self.selected_hashes()
        } else {
            vec![hash.to_owned()]
        }
    }

    fn selected_hashes(&self) -> Vec<String> {
        self.snapshots
            .iter()
            .filter(|snapshot| self.selected.contains(&snapshot.hash))
            .map(|snapshot| snapshot.hash.clone())
            .collect()
    }

    fn pause_selected(&self) {
        for hash in self.selected_hashes() {
            self.engine.pause(&hash);
        }
    }

    fn resume_selected(&self) {
        for hash in self.selected_hashes() {
            self.engine.resume(&hash);
        }
    }

    fn open_folder(path: &str) {
        #[cfg(windows)]
        let _ = Command::new("explorer").arg(path).spawn();
        #[cfg(not(windows))]
        let _ = Command::new("xdg-open").arg(path).spawn();
    }

    fn copy_magnet(&mut self, ctx: &eframe::egui::Context, hash: &str) {
        if let Some(path) = self.engine.torrent_file_path(hash) {
            if let Ok(data) = fs::read(path) {
                if let Ok(meta) = TorrentMeta::from_bytes(&data) {
                    ctx.copy_text(meta.magnet_uri());
                    self.status = "Магнит скопирован".into();
                    return;
                }
            }
        }
        if let Some(snapshot) = self.snapshots.iter().find(|snapshot| snapshot.hash == hash) {
            ctx.copy_text(format!(
                "magnet:?xt=urn:btih:{}&dn={}",
                snapshot.hash, snapshot.name
            ));
            self.status = "Магнит скопирован".into();
        }
    }

    fn update_fades(&mut self, ctx: &eframe::egui::Context) {
        let add_open = self
            .add_dialog
            .as_ref()
            .is_some_and(|dialog| !dialog.closing);
        let magnet_open = self
            .magnet_dialog
            .as_ref()
            .is_some_and(|dialog| !dialog.closing);
        let remove_open = self.remove_dialog.is_some() && !self.remove_dialog_closing;
        let error_open = self.error_dialog.is_some() && !self.error_dialog_closing;
        self.add_fade = ctx.animate_bool_with_time(Id::unique("fade-add"), add_open, 0.16);
        self.magnet_fade = ctx.animate_bool_with_time(Id::unique("fade-magnet"), magnet_open, 0.16);
        self.remove_fade = ctx.animate_bool_with_time(Id::unique("fade-remove"), remove_open, 0.16);
        self.error_fade = ctx.animate_bool_with_time(Id::unique("fade-error"), error_open, 0.16);
        self.modal_fade = ctx.animate_bool_with_time(
            Id::unique("fade-modal-backdrop"),
            add_open || magnet_open || remove_open || error_open,
            0.18,
        );
    }

    fn show(&mut self, ui: &mut Ui) {
        self.update_fades(ui.ctx());
        paint_background(ui);
        let app_rect = ui.max_rect();
        let shadow = Shadow {
            offset: [0, 24],
            blur: 64,
            spread: 0,
            color: rgba(0x00000080),
        };
        ui.painter().add(shadow.as_shape(app_rect, 0));
        self.backdrop_blur.paint(ui, app_rect, 40.0);
        ui.painter().rect_filled(app_rect, 0.0, SURFACE_APP);
        ui.painter().rect_stroke(
            app_rect,
            0.0,
            Stroke::new(1.0, rgba(0xFFFFFF17)),
            StrokeKind::Inside,
        );
        ui.scope_builder(UiBuilder::new().max_rect(app_rect), |ui: &mut Ui| {
            ui.set_clip_rect(app_rect);
            self.titlebar(ui);
            match self.screen {
                Screen::Settings => self.settings_screen(ui),
                Screen::Main if !self.engine.is_ready() && self.snapshots.is_empty() => {
                    self.loading_screen(ui)
                }
                Screen::Main if self.snapshots.is_empty() => self.empty_screen(ui),
                Screen::Main => self.main_screen(ui),
            }
        });
        self.resize_handles(ui);
        self.drop_overlay(ui);
        let modal_present = self.add_dialog.is_some()
            || self.magnet_dialog.is_some()
            || self.remove_dialog.is_some()
            || self.error_dialog.is_some();
        if self.modal_fade > 0.001 || modal_present {
            self.backdrop_blur.paint(ui, ui.max_rect(), 20.0);
            ui.painter().rect_filled(
                ui.max_rect(),
                0.0,
                rgba(0x0A0C12A6).gamma_multiply(self.modal_fade),
            );
        }
    }

    fn resize_handles(&self, ui: &mut Ui) {
        if ui.input(|input| input.viewport().maximized.unwrap_or(false)) {
            return;
        }
        use eframe::egui::{CursorIcon, ResizeDirection};

        let rect = ui.max_rect();
        let edge = 6.0;
        let corner = 12.0;
        let zones = [
            (
                Rect::from_min_size(rect.min, Vec2::new(rect.width(), edge)),
                ResizeDirection::North,
                CursorIcon::ResizeVertical,
            ),
            (
                Rect::from_min_size(
                    pos2(rect.left(), rect.bottom() - edge),
                    Vec2::new(rect.width(), edge),
                ),
                ResizeDirection::South,
                CursorIcon::ResizeVertical,
            ),
            (
                Rect::from_min_size(rect.min, Vec2::new(edge, rect.height())),
                ResizeDirection::West,
                CursorIcon::ResizeHorizontal,
            ),
            (
                Rect::from_min_size(
                    pos2(rect.right() - edge, rect.top()),
                    Vec2::new(edge, rect.height()),
                ),
                ResizeDirection::East,
                CursorIcon::ResizeHorizontal,
            ),
            (
                Rect::from_min_size(rect.min, Vec2::splat(corner)),
                ResizeDirection::NorthWest,
                CursorIcon::ResizeNwSe,
            ),
            (
                Rect::from_min_size(pos2(rect.right() - corner, rect.top()), Vec2::splat(corner)),
                ResizeDirection::NorthEast,
                CursorIcon::ResizeNeSw,
            ),
            (
                Rect::from_min_size(
                    pos2(rect.left(), rect.bottom() - corner),
                    Vec2::splat(corner),
                ),
                ResizeDirection::SouthWest,
                CursorIcon::ResizeNeSw,
            ),
            (
                Rect::from_min_size(
                    rect.right_bottom() - Vec2::splat(corner),
                    Vec2::splat(corner),
                ),
                ResizeDirection::SouthEast,
                CursorIcon::ResizeNwSe,
            ),
        ];
        for (index, (zone, direction, cursor)) in zones.into_iter().enumerate() {
            let response = ui.interact(zone, Id::unique(("window-resize", index)), Sense::drag());
            if response.hovered() || response.dragged() {
                ui.ctx().set_cursor_icon(cursor);
            }
            if response.drag_started() {
                ui.ctx()
                    .send_viewport_cmd(ViewportCommand::BeginResize(direction));
            }
        }
    }

    fn titlebar(&mut self, ui: &mut Ui) {
        let rect = Rect::from_min_size(
            ui.max_rect().min,
            Vec2::new(ui.max_rect().width(), TITLEBAR_HEIGHT),
        );
        let drag = ui.interact(rect, Id::unique("app-titlebar"), Sense::drag());
        if drag.dragged() {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
        ui.scope_builder(UiBuilder::new().max_rect(rect), |ui: &mut Ui| {
            ui.put(
                Rect::from_min_size(rect.min + Vec2::new(24.0, 22.0), Vec2::splat(20.0)),
                |ui: &mut Ui| app_icon(ui, 20.0),
            );
            ui.painter().text(
                rect.min + Vec2::new(52.0, 19.0),
                Align2::LEFT_TOP,
                "PureTorrent",
                FontId::new(17.0, manrope(700)),
                TEXT_PRIMARY,
            );
            for (x, glyph) in [
                (rect.width() - 100.0, Icon::Minus),
                (rect.width() - 70.0, Icon::Square),
                (rect.width() - 40.0, Icon::Close),
            ] {
                if ui
                    .put(
                        Rect::from_min_size(rect.min + Vec2::new(x, 17.0), Vec2::splat(28.0)),
                        |ui: &mut Ui| icon_button(ui, glyph, 28.0, TEXT_DIM),
                    )
                    .clicked()
                {
                    match glyph {
                        Icon::Close => ui.ctx().send_viewport_cmd(ViewportCommand::Close),
                        Icon::Square => {
                            let maximized =
                                ui.input(|input| input.viewport().maximized.unwrap_or(false));
                            ui.ctx()
                                .send_viewport_cmd(ViewportCommand::Maximized(!maximized));
                        }
                        _ => ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true)),
                    }
                }
            }
        });
        ui.painter().line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            Stroke::new(1.0, BORDER_SOFT),
        );
        ui.add_space(TITLEBAR_HEIGHT);
    }

    fn loading_screen(&self, ui: &mut Ui) {
        let hero = Rect::from_center_size(ui.max_rect().center(), Vec2::new(400.0, 240.0));
        ui.scope_builder(UiBuilder::new().max_rect(hero), |ui: &mut Ui| {
            ui.with_layout(Layout::top_down(Align::Center), |ui: &mut Ui| {
                let (spinner_rect, _) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover());
                let center = spinner_rect.center();
                ui.painter()
                    .circle_stroke(center, 18.0, Stroke::new(3.0, ACCENT_SOFT));
                let start = ui.ctx().input(|input| input.time) as f32 * 3.0;
                let points = (0..=24)
                    .map(|step| {
                        let angle = start + step as f32 / 24.0 * std::f32::consts::TAU * 0.75;
                        center + Vec2::new(angle.cos(), angle.sin()) * 18.0
                    })
                    .collect();
                ui.painter().add(eframe::egui::Shape::line(
                    points,
                    Stroke::new(3.0, ACCENT_PRIMARY),
                ));
                ui.add_space(24.0);
                ui.label(text("Восстанавливаем раздачи", 20.0, 700, TEXT_PRIMARY));
                ui.add_space(12.0);
                ui.label(text(
                    "Загружаем сохранённый список и состояние файлов",
                    13.0,
                    400,
                    TEXT_SECONDARY,
                ));
                ui.ctx().request_repaint_after(Duration::from_millis(33));
            });
        });
    }

    fn empty_screen(&mut self, ui: &mut Ui) {
        let hero = Rect::from_center_size(ui.max_rect().center(), Vec2::new(400.0, 380.0));
        ui.scope_builder(UiBuilder::new().max_rect(hero), |ui: &mut Ui| {
            ui.with_layout(Layout::top_down(Align::Center), |ui: &mut Ui| {
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(96.0), Sense::hover());
            ui.painter().circle_filled(icon_rect.center(), 48.0, ACCENT_SOFT);
            ui.painter().circle_stroke(icon_rect.center(), 48.0, Stroke::new(1.0, rgba(0x5CC8FF33)));
            ui.put(
                Rect::from_center_size(icon_rect.center(), Vec2::splat(36.0)),
                |ui: &mut Ui| app_icon(ui, 36.0),
            );
            ui.add_space(36.0);
            ui.label(text("Пока нет ни одной раздачи", 20.0, 700, TEXT_PRIMARY));
            ui.add_space(12.0);
            ui.label(
                text(
                    "Откройте .torrent-файл, вставьте magnet-ссылку\nили просто перетащите файлы в окно приложения",
                    13.0,
                    400,
                    TEXT_SECONDARY,
                )
                .family(manrope(400)),
            );
            ui.add_space(28.0);
            if button_sized(
                ui,
                "Открыть .torrent",
                ButtonVariant::Primary,
                ButtonState::Default,
                Vec2::new(200.0, 44.0),
            )
            .clicked()
            {
                self.open_torrent_files();
            }
            ui.add_space(12.0);
            if button_sized(
                ui,
                "Magnet-ссылка",
                ButtonVariant::Secondary,
                ButtonState::Default,
                Vec2::new(200.0, 44.0),
            )
            .clicked()
            {
                self.magnet_dialog = Some(MagnetDialog::new(
                    String::new(),
                    &self.engine.settings().download_dir,
                ));
            }
        });
        });
        self.statusbar(ui, true);
    }

    fn main_screen(&mut self, ui: &mut Ui) {
        let full = ui.max_rect();
        let start = full.min + Vec2::new(0.0, TITLEBAR_HEIGHT);
        let height = full.height() - TITLEBAR_HEIGHT;
        let sidebar = Rect::from_min_size(start, Vec2::new(SIDEBAR_WIDTH, height));
        let content = Rect::from_min_size(
            start + Vec2::new(SIDEBAR_WIDTH, 0.0),
            Vec2::new(full.width() - SIDEBAR_WIDTH, height),
        );
        ui.scope_builder(UiBuilder::new().max_rect(sidebar), |ui: &mut Ui| {
            self.sidebar(ui)
        });
        ui.scope_builder(UiBuilder::new().max_rect(content), |ui: &mut Ui| {
            self.main_content(ui)
        });
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let origin = ui.max_rect().min;
        ui.painter().text(
            origin + Vec2::new(20.0, 24.0),
            Align2::LEFT_TOP,
            "Раздачи",
            FontId::new(11.0, manrope(600)),
            TEXT_DIM,
        );
        let filters = [
            (Filter::All, self.snapshots.len()),
            (Filter::Downloading, self.count_state(STATE_DOWNLOADING)),
            (Filter::Seeding, self.count_state(STATE_SEEDING)),
            (Filter::Paused, self.count_state(STATE_PAUSED)),
            (Filter::Errors, self.count_state(STATE_ERROR)),
        ];
        for ((filter, count), y) in filters.into_iter().zip([48.0, 88.0, 128.0, 168.0, 208.0]) {
            let selected = self.filter == filter;
            let rect = Rect::from_min_size(origin + Vec2::new(16.0, y), Vec2::new(200.0, 36.0));
            if nav_item_at(ui, rect, filter.label(), filter.icon(), count, selected).clicked() {
                self.filter = filter;
            }
        }
        let settings = Rect::from_min_size(
            origin + Vec2::new(16.0, ui.max_rect().height() - 48.0),
            Vec2::new(200.0, 40.0),
        );
        if nav_item_at(ui, settings, "Настройки", Icon::Settings, 0, false).clicked() {
            self.settings_dialog = Some(self.engine.settings());
            self.screen = Screen::Settings;
        }
    }

    fn count_state(&self, state: &str) -> usize {
        self.snapshots
            .iter()
            .filter(|snapshot| {
                if state == STATE_PAUSED {
                    snapshot.paused || snapshot.state == STATE_PAUSED
                } else {
                    snapshot.state == state
                }
            })
            .count()
    }

    fn main_content(&mut self, ui: &mut Ui) {
        let origin = ui.max_rect().min;
        ui.painter().text(
            origin + Vec2::new(32.0, 24.0),
            Align2::LEFT_TOP,
            self.filter.label(),
            FontId::new(26.0, manrope(700)),
            TEXT_PRIMARY,
        );
        let total_size: u64 = self.snapshots.iter().map(|snapshot| snapshot.size).sum();
        ui.painter().text(
            origin + Vec2::new(32.0, 62.0),
            Align2::LEFT_TOP,
            format!(
                "{} {}, выбрано {}, всего {}",
                self.snapshots.len(),
                plural(self.snapshots.len(), "раздача", "раздачи", "раздач"),
                self.selected.len(),
                human_size(total_size)
            ),
            FontId::new(13.0, manrope(400)),
            TEXT_SECONDARY,
        );
        if ui
            .put(
                Rect::from_min_size(
                    origin + Vec2::new(ui.max_rect().width() - 404.0, 20.0),
                    Vec2::new(168.0, 44.0),
                ),
                |ui: &mut Ui| {
                    button_sized(
                        ui,
                        "Magnet-ссылка",
                        ButtonVariant::Secondary,
                        ButtonState::Default,
                        Vec2::new(168.0, 44.0),
                    )
                },
            )
            .clicked()
        {
            self.magnet_dialog = Some(MagnetDialog::new(
                String::new(),
                &self.engine.settings().download_dir,
            ));
        }
        if ui
            .put(
                Rect::from_min_size(
                    origin + Vec2::new(ui.max_rect().width() - 224.0, 20.0),
                    Vec2::new(192.0, 44.0),
                ),
                |ui: &mut Ui| {
                    button_sized(
                        ui,
                        "Открыть .torrent",
                        ButtonVariant::Primary,
                        ButtonState::Default,
                        Vec2::new(192.0, 44.0),
                    )
                },
            )
            .clicked()
        {
            self.open_torrent_files();
        }
        if !self.selected.is_empty() {
            let rect = Rect::from_min_size(origin + Vec2::new(32.0, 88.0), Vec2::new(448.0, 40.0));
            ui.painter().rect_filled(rect, 12.0, rgba(0xFFFFFF06));
            ui.painter().rect_stroke(
                rect,
                12.0,
                Stroke::new(1.0, rgba(0xFFFFFF0D)),
                StrokeKind::Inside,
            );
            text_in_rect(
                ui,
                Rect::from_min_size(rect.min + Vec2::new(16.0, 5.0), Vec2::new(88.0, 30.0)),
                &format!("Выбрано {}", self.selected.len()),
                FontId::new(13.0, manrope(400)),
                TEXT_SECONDARY,
                0.0,
                Align::Min,
            );
            ui.scope_builder(UiBuilder::new().max_rect(rect), |ui: &mut Ui| {
                if bulk_action_at(
                    ui,
                    Rect::from_min_size(rect.min + Vec2::new(104.0, 5.0), Vec2::new(118.0, 30.0)),
                    "Продолжить",
                    Icon::Play,
                    false,
                )
                .clicked()
                {
                    self.resume_selected();
                }
                if bulk_action_at(
                    ui,
                    Rect::from_min_size(rect.min + Vec2::new(232.0, 5.0), Vec2::new(88.0, 30.0)),
                    "Пауза",
                    Icon::Pause,
                    false,
                )
                .clicked()
                {
                    self.pause_selected();
                }
                if bulk_action_at(
                    ui,
                    Rect::from_min_size(rect.min + Vec2::new(330.0, 5.0), Vec2::new(96.0, 30.0)),
                    "Удалить",
                    Icon::Trash,
                    true,
                )
                .clicked()
                {
                    self.remove_dialog = Some((self.selected_hashes(), false));
                }
            });
        }
        let list = Rect::from_min_size(
            origin + Vec2::new(32.0, 140.0),
            Vec2::new(ui.max_rect().width() - 64.0, ui.max_rect().height() - 208.0),
        );
        self.torrent_table(ui, list);
        self.statusbar(ui, false);
    }

    fn torrent_table(&mut self, ui: &mut Ui, rect: Rect) {
        ui.allocate_rect(rect, Sense::hover());
        self.backdrop_blur.paint(ui, rect, 20.0);
        ui.painter().rect_filled(rect, 16.0, SURFACE_PANEL);
        ui.painter().rect_stroke(
            rect,
            16.0,
            Stroke::new(1.0, BORDER_SOFT),
            StrokeKind::Inside,
        );
        let mut snapshots: Vec<Snapshot> = self
            .snapshots
            .iter()
            .filter(|snapshot| self.filter.matches(snapshot))
            .cloned()
            .collect();
        snapshots.sort_by(|a, b| {
            let ordering = match self.sort_column {
                SortColumn::Name => a
                    .name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| a.hash.cmp(&b.hash)),
                SortColumn::Status => status_of(a)
                    .label()
                    .cmp(status_of(b).label())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                SortColumn::Speed => a.dl.cmp(&b.dl).then_with(|| a.ul.cmp(&b.ul)),
                SortColumn::Peers => a.peers.cmp(&b.peers).then_with(|| a.seeds.cmp(&b.seeds)),
                SortColumn::Eta => a.eta.cmp(&b.eta),
            };
            if self.sort_ascending {
                ordering
            } else {
                ordering.reverse()
            }
        });
        self.visible_order = snapshots
            .iter()
            .map(|snapshot| snapshot.hash.clone())
            .collect();
        let visible: HashSet<String> = snapshots
            .iter()
            .map(|snapshot| snapshot.hash.clone())
            .collect();
        let selected_visible = snapshots
            .iter()
            .filter(|snapshot| self.selected.contains(&snapshot.hash))
            .count();
        let all_state = if selected_visible == snapshots.len() && !snapshots.is_empty() {
            CheckState::Checked
        } else if selected_visible == 0 {
            CheckState::Unchecked
        } else {
            CheckState::Indeterminate
        };
        if ui
            .put(table_header_cell(rect, 12.0, 18.0), |ui: &mut Ui| {
                checkbox_with_state(ui, all_state, "", true)
            })
            .clicked()
        {
            if all_state == CheckState::Checked {
                self.selected.retain(|hash| !visible.contains(hash));
            } else {
                self.selected.extend(visible);
            }
        }
        let columns = TableColumns::new(rect.width());
        for (x, title, width, column) in [
            (
                columns.name,
                "Название",
                columns.name_width(),
                SortColumn::Name,
            ),
            (
                columns.status,
                "Состояние",
                columns.speed - columns.status - 16.0,
                SortColumn::Status,
            ),
            (
                columns.speed,
                "Скорость",
                columns.peers - columns.speed - 16.0,
                SortColumn::Speed,
            ),
            (
                columns.peers,
                "Пиры, сиды",
                columns.eta - columns.peers - 16.0,
                SortColumn::Peers,
            ),
            (
                columns.eta,
                "Осталось",
                columns.more - columns.eta - 16.0,
                SortColumn::Eta,
            ),
        ] {
            let active = self.sort_column == column;
            let label = if active {
                format!("{title} {}", if self.sort_ascending { "↑" } else { "↓" })
            } else {
                title.to_owned()
            };
            let header = table_header_cell(rect, x, width);
            if ui
                .interact(header, Id::unique(("torrent-sort", title)), Sense::click())
                .clicked()
            {
                if active {
                    self.sort_ascending = !self.sort_ascending;
                } else {
                    self.sort_column = column;
                    self.sort_ascending = true;
                }
            }
            text_in_rect(
                ui,
                header,
                &label,
                FontId::new(11.0, manrope(600)),
                if active { TEXT_SECONDARY } else { TEXT_DIM },
                0.8,
                Align::Min,
            );
        }
        ui.painter().line_segment(
            [
                rect.min + Vec2::new(0.0, 43.0),
                rect.min + Vec2::new(rect.width(), 43.0),
            ],
            Stroke::new(1.0, BORDER_SOFT),
        );
        let body_rect = Rect::from_min_size(
            rect.min + Vec2::new(0.0, 44.0),
            Vec2::new(rect.width(), rect.height() - 44.0),
        );
        ui.scope_builder(UiBuilder::new().max_rect(body_rect), |ui: &mut Ui| {
            eframe::egui::ScrollArea::vertical()
                .max_height(body_rect.height())
                .show(ui, |ui: &mut Ui| {
                    ui.set_width(rect.width());
                    for (index, snapshot) in snapshots.into_iter().enumerate() {
                        let row_rect =
                            Rect::from_min_size(ui.cursor().min, Vec2::new(rect.width(), 84.0));
                        self.torrent_row(ui, row_rect, &snapshot, index);
                        ui.allocate_rect(row_rect, Sense::hover());
                    }
                });
        });
    }

    fn torrent_row(&mut self, ui: &mut Ui, rect: Rect, snapshot: &Snapshot, index: usize) {
        let columns = TableColumns::new(rect.width());
        let hash = snapshot.hash.clone();
        let checked = self.selected.contains(&hash);
        if checked || index % 2 == 1 {
            ui.painter().rect_filled(rect, 0.0, SURFACE_PANEL);
        }
        if ui
            .put(
                Rect::from_min_size(rect.min + Vec2::new(12.0, 33.0), Vec2::new(18.0, 18.0)),
                |ui: &mut Ui| {
                    checkbox_with_state(
                        ui,
                        if checked {
                            CheckState::Checked
                        } else {
                            CheckState::Unchecked
                        },
                        "",
                        true,
                    )
                },
            )
            .clicked()
        {
            if checked {
                self.selected.remove(&hash);
            } else {
                self.selected.insert(hash.clone());
            }
        }
        let name_rect = Rect::from_min_size(
            rect.min + Vec2::new(columns.name, 0.0),
            Vec2::new(columns.name_width(), 84.0),
        );
        let name_response = ui.interact(name_rect, Id::unique(&hash), Sense::click());
        if name_response.clicked() {
            let modifiers = name_response.ctx.input(|input| input.modifiers);
            self.select_row(&hash, modifiers);
        }
        if name_response.double_clicked() {
            Self::open_folder(&snapshot.save_path);
        }
        name_response.context_menu(|ui: &mut Ui| self.context_menu(ui, snapshot));
        text_ellipsized(
            ui.painter(),
            rect.min + Vec2::new(columns.name, 16.0),
            columns.name_width(),
            &snapshot.name,
            FontId::new(15.0, manrope(600)),
            TEXT_PRIMARY,
        );
        let (meta, meta_color) = self.meta_text(snapshot);
        name_response
            .clone()
            .on_hover_text(format!("{}\n{}", snapshot.save_path, meta));
        text_ellipsized(
            ui.painter(),
            rect.min + Vec2::new(columns.name, 40.0),
            columns.name_width(),
            &meta,
            FontId::new(12.0, manrope(400)),
            meta_color,
        );
        let track = Rect::from_min_size(
            rect.min + Vec2::new(columns.name, 62.0),
            Vec2::new(columns.track_width(), 6.0),
        );
        ui.painter().rect_filled(track, 3.0, BORDER_GLASS);
        let fraction = snapshot.progress.clamp(0.0, 1.0) as f32;
        if fraction > 0.0 {
            let fill = Rect::from_min_size(track.min, Vec2::new(track.width() * fraction, 6.0));
            if fraction >= 1.0 {
                ui.painter().rect_filled(fill, 3.0, STATUS_GREEN);
            } else if snapshot.paused {
                ui.painter().rect_filled(fill, 3.0, TEXT_DIM);
            } else if status_of(snapshot) == Status::Downloading {
                gradient_rect_rounded(
                    ui.painter(),
                    fill,
                    3.0,
                    ACCENT_GRADIENT_START,
                    ACCENT_GRADIENT_END,
                );
            } else {
                ui.painter()
                    .rect_filled(fill, 3.0, status_of(snapshot).color());
            }
        }
        let percent = if snapshot.state == STATE_METADATA {
            "—".into()
        } else {
            format!("{}%", (snapshot.progress * 100.0).round() as u32)
        };
        let galley =
            ui.painter()
                .layout_no_wrap(percent, FontId::new(12.0, jetbrains(400)), TEXT_PRIMARY);
        let percent_pos = pos2(
            rect.min.x + columns.percent_x(),
            track.center().y - galley.mesh_bounds.center().y,
        );
        ui.painter().galley(percent_pos, galley, TEXT_PRIMARY);
        ui.put(
            Rect::from_min_size(
                rect.min + Vec2::new(columns.status, 28.0),
                Vec2::new(112.0, 28.0),
            ),
            |ui: &mut Ui| status_badge(ui, status_of(snapshot)),
        );
        speed_cell_at(ui, rect, snapshot, columns.speed);
        ui.painter().text(
            rect.min + Vec2::new(columns.peers, 33.0),
            Align2::LEFT_TOP,
            if snapshot.paused {
                "—".into()
            } else {
                format!("{}, {}", snapshot.peers, snapshot.seeds)
            },
            FontId::new(12.0, jetbrains(400)),
            TEXT_SECONDARY,
        );
        ui.painter().text(
            rect.min + Vec2::new(columns.eta, 30.0),
            Align2::LEFT_TOP,
            eta_str(snapshot.eta),
            FontId::new(13.0, manrope(400)),
            TEXT_SECONDARY,
        );
        let more = ui.put(
            Rect::from_min_size(
                rect.min + Vec2::new(columns.more, 28.0),
                Vec2::new(28.0, 28.0),
            ),
            |ui: &mut Ui| icon_button(ui, Icon::Ellipsis, 28.0, TEXT_DIM),
        );
        more.context_menu(|ui: &mut Ui| self.context_menu(ui, snapshot));
        ui.painter().line_segment(
            [
                rect.min + Vec2::new(16.0, 83.0),
                rect.min + Vec2::new(rect.width() - 16.0, 83.0),
            ],
            Stroke::new(1.0, BORDER_SOFT),
        );
    }

    fn meta_text(&self, snapshot: &Snapshot) -> (String, Color32) {
        if snapshot.state == STATE_METADATA {
            return ("Получение метаданных по magnet".into(), STATUS_AMBER);
        }
        if snapshot.state == STATE_ERROR && !snapshot.error.is_empty() {
            return (snapshot.error.clone(), rgba(0xFF9B9BFF));
        }
        if let Some(debug) = self.debug.iter().find(|debug| debug.hash == snapshot.hash) {
            if !debug.tracker_error.is_empty() {
                return (
                    format!("{}. Продолжаю попытки", debug.tracker_error),
                    rgba(0xFF9B9BFF),
                );
            }
        }
        (
            format!(
                "Выбрано {} из {}, получено {}",
                human_size(snapshot.size),
                human_size(snapshot.total_size),
                human_size(snapshot.done)
            ),
            TEXT_SECONDARY,
        )
    }

    fn context_menu(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        ui.scope(|ui: &mut Ui| {
            ui.set_min_width(208.0);
            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
            ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);
            ui.spacing_mut().interact_size.y = 26.0;
            let style = ui.style_mut();
            style
                .text_styles
                .insert(TextStyle::Button, FontId::new(13.0, manrope(500)));
            style
                .text_styles
                .insert(TextStyle::Body, FontId::new(13.0, manrope(400)));
            for widget in [
                &mut style.visuals.widgets.inactive,
                &mut style.visuals.widgets.hovered,
                &mut style.visuals.widgets.active,
            ] {
                widget.corner_radius = eframe::egui::CornerRadius::same(6);
            }

            let hashes = self.context_hashes(&snapshot.hash);
            if snapshot.paused {
                if ui.button("Продолжить").clicked() {
                    for hash in &hashes {
                        self.engine.resume(hash);
                    }
                    ui.close();
                }
            } else if ui.button("Пауза").clicked() {
                for hash in &hashes {
                    self.engine.pause(hash);
                }
                ui.close();
            }
            let mut sequential = snapshot.sequential;
            if ui
                .checkbox(&mut sequential, "Последовательная загрузка")
                .changed()
            {
                for hash in &hashes {
                    self.engine.set_sequential(hash, sequential);
                }
            }
            if ui.button("Перепроверить файлы").clicked() {
                for hash in &hashes {
                    self.engine.force_recheck(hash);
                }
                ui.close();
            }
            ui.separator();
            if ui.button("Открыть папку").clicked() {
                Self::open_folder(&snapshot.save_path);
                ui.close();
            }
            if ui.button("Копировать magnet-ссылку").clicked() {
                self.copy_magnet(ui.ctx(), &snapshot.hash);
                ui.close();
            }
            ui.separator();
            if ui.button("Удалить…").clicked() {
                self.remove_dialog = Some((hashes, false));
                ui.close();
            }
        });
    }

    fn statusbar(&self, ui: &mut Ui, empty: bool) {
        let rect = Rect::from_min_size(
            pos2(ui.max_rect().left(), ui.max_rect().bottom() - 56.0),
            Vec2::new(ui.max_rect().width(), 56.0),
        );
        ui.painter().line_segment(
            [rect.left_top(), rect.right_top()],
            Stroke::new(1.0, BORDER_SOFT),
        );
        let origin = if empty {
            rect.min
        } else {
            rect.min - Vec2::new(SIDEBAR_WIDTH, 0.0)
        };
        let (dot_x, text_x) = if empty { (24.0, 40.0) } else { (264.0, 280.0) };
        ui.painter().circle_filled(
            origin + Vec2::new(dot_x, 24.0),
            4.0,
            if empty { STATUS_AMBER } else { STATUS_GREEN },
        );
        let net = if empty {
            "Ожидание раздач"
        } else {
            "Подключено"
        };
        ui.painter().text(
            origin + Vec2::new(text_x, 16.0),
            Align2::LEFT_TOP,
            net,
            FontId::new(13.0, manrope(400)),
            TEXT_SECONDARY,
        );
        if !empty {
            let (down, up) = self.engine.totals();
            for (x, value) in [
                (368.0, format!("DHT: {} узлов", self.engine.dht_nodes())),
                (484.0, format!("Порт: {}", self.engine.listen_port())),
                (
                    592.0,
                    format!(
                        "MSE: {}",
                        if self.engine.settings().encrypt {
                            "вкл"
                        } else {
                            "выкл"
                        }
                    ),
                ),
            ] {
                ui.painter().text(
                    origin + Vec2::new(x, 16.0),
                    Align2::LEFT_TOP,
                    value,
                    FontId::new(12.0, jetbrains(400)),
                    TEXT_DIM,
                );
            }
            ui.painter().text(
                pos2(rect.right() - 144.0, rect.min.y + 18.0),
                Align2::RIGHT_TOP,
                format!("↓ {}", human_rate(down)),
                FontId::new(14.0, jetbrains(600)),
                TEXT_PRIMARY,
            );
            ui.painter().text(
                pos2(rect.right() - 32.0, rect.min.y + 17.0),
                Align2::RIGHT_TOP,
                format!("↑ {}", human_rate(up)),
                FontId::new(12.0, jetbrains(400)),
                TEXT_SECONDARY,
            );
        }
        if !self.status.is_empty() {
            let hover_rect =
                Rect::from_min_size(origin + Vec2::new(text_x, 12.0), Vec2::new(100.0, 24.0));
            ui.interact(hover_rect, Id::unique("network-status"), Sense::hover())
                .on_hover_text(&self.status);
        }
    }

    fn open_torrent_files(&mut self) {
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter("Торренты", &["torrent"])
            .pick_files()
        {
            for path in paths {
                self.add_torrent_path(path, true);
            }
        }
    }

    fn drop_overlay(&self, ui: &mut Ui) {
        let hovered = ui.input(|input| !input.raw.hovered_files.is_empty());
        let fade = ui
            .ctx()
            .animate_bool_with_time(Id::unique("fade-drop-overlay"), hovered, 0.18);
        if fade <= 0.001 {
            return;
        }
        let rect = ui.max_rect();
        self.backdrop_blur.paint(ui, rect, 14.0);
        ui.scope_builder(UiBuilder::new().max_rect(rect), |ui: &mut Ui| {
            ui.set_opacity(fade);
            ui.painter().rect_filled(rect, 0.0, rgba(0x0A0C12A6));
            let border = rect.shrink(32.0);
            dashed_rect(ui, border, 2.0, rgba(0x5CC8FF80));
            let center = rect.center();
            let icon_center = center - Vec2::new(0.0, 36.0);
            ui.painter().circle_filled(icon_center, 48.0, ACCENT_SOFT);
            ui.painter()
                .circle_stroke(icon_center, 48.0, Stroke::new(1.0, rgba(0x5CC8FF40)));
            ui.put(
                Rect::from_center_size(icon_center, Vec2::splat(96.0)),
                |ui: &mut Ui| icon(ui, Icon::FileDownload, 40.0, ACCENT_PRIMARY),
            );
            ui.painter().text(
                center + Vec2::new(0.0, 49.0),
                Align2::CENTER_CENTER,
                "Отпустите, чтобы добавить раздачу",
                FontId::new(26.0, manrope(700)),
                TEXT_PRIMARY,
            );
            ui.painter().text(
                center + Vec2::new(0.0, 77.0),
                Align2::CENTER_CENTER,
                "Файлы .torrent, можно перетащить несколько сразу",
                FontId::new(14.0, manrope(400)),
                TEXT_SECONDARY,
            );
        });
    }
}

fn paint_background(ui: &mut Ui) {
    let rect = ui.max_rect();
    ui.painter().rect_filled(rect, 0.0, BG_BASE);
    gradient_rect(ui.painter(), rect, BG_BASE, rgba(0x0D1320FF));
    let teal = rect.left_top() + Vec2::new(300.0, 300.0);
    let indigo = rect.left_top() + Vec2::new(rect.width() - 320.0, rect.height() - 260.0);
    radial_glow(ui, teal, 340.0, GLOW_TEAL);
    radial_glow(ui, indigo, 380.0, GLOW_INDIGO);
}

fn radial_glow(ui: &mut Ui, center: eframe::egui::Pos2, radius: f32, color: Color32) {
    for step in (1..=24).rev() {
        let fraction = step as f32 / 24.0;
        let alpha = (1.0 - fraction).powi(2);
        ui.painter()
            .circle_filled(center, radius * fraction, color.gamma_multiply(alpha));
    }
}

fn bulk_action_at(ui: &mut Ui, rect: Rect, label: &str, glyph: Icon, danger: bool) -> Response {
    let response = ui.interact(rect, Id::unique(("bulk-action", label)), Sense::click());
    let hover =
        ui.ctx()
            .animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.10);
    let pressed = ui.ctx().animate_bool_with_time(
        response.id.with("pressed"),
        response.is_pointer_button_down_on(),
        0.08,
    );
    let color = if danger { STATUS_RED } else { TEXT_PRIMARY };
    let fill = if danger {
        STATUS_RED.gamma_multiply(0.12 + 0.06 * hover + 0.08 * pressed)
    } else {
        rgba(0xFFFFFF0A)
            .lerp_to_gamma(ACCENT_SOFT, hover)
            .lerp_to_gamma(ACCENT_PRIMARY.gamma_multiply(0.22), pressed)
    };
    ui.painter().rect_filled(rect, 15.0, fill);
    ui.painter().rect_stroke(
        rect,
        15.0,
        if danger {
            Stroke::new(1.0, rgba(0xFF6B6B40))
        } else {
            Stroke::NONE
        },
        StrokeKind::Inside,
    );
    let font = FontId::new(12.0, manrope(if danger { 600 } else { 500 }));
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, color);
    let start_x = rect.center().x - (17.0 + galley.size().x) / 2.0;
    ui.put(
        Rect::from_center_size(pos2(start_x + 5.5, rect.center().y), Vec2::splat(11.0)),
        |ui: &mut Ui| icon(ui, glyph, 11.0, color),
    );
    ui.painter().galley(
        pos2(start_x + 17.0, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    response
}

fn table_header_cell(rect: Rect, x: f32, width: f32) -> Rect {
    Rect::from_min_size(rect.min + Vec2::new(x, 12.0), Vec2::new(width, 18.0))
}

fn nav_item_at(
    ui: &mut Ui,
    rect: Rect,
    label: &str,
    glyph: Icon,
    count: usize,
    selected: bool,
) -> Response {
    let response = ui.interact(rect, Id::unique(label), Sense::click());
    let hover =
        ui.ctx()
            .animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.12);
    let selection = ui
        .ctx()
        .animate_bool_with_time(response.id.with("selected"), selected, 0.14);
    let pressed = ui.ctx().animate_bool_with_time(
        response.id.with("pressed"),
        response.is_pointer_button_down_on(),
        0.08,
    );
    let color = TEXT_SECONDARY
        .lerp_to_gamma(ACCENT_PRIMARY, selection)
        .lerp_to_gamma(TEXT_PRIMARY, hover * (1.0 - selection));
    let fill = Color32::TRANSPARENT
        .lerp_to_gamma(SURFACE_GLASS, hover * 0.7)
        .lerp_to_gamma(ACCENT_SOFT, selection)
        .lerp_to_gamma(ACCENT_PRIMARY.gamma_multiply(0.18), pressed);
    ui.painter().rect_filled(rect, 10.0, fill);
    ui.painter().rect_stroke(
        rect,
        10.0,
        Stroke::new(
            1.0,
            Color32::TRANSPARENT.lerp_to_gamma(rgba(0x5CC8FF33), selection),
        ),
        StrokeKind::Inside,
    );
    ui.put(
        Rect::from_min_size(
            rect.min + Vec2::new(12.0, (rect.height() - 16.0) / 2.0),
            Vec2::splat(16.0),
        ),
        |ui: &mut Ui| icon(ui, glyph, 16.0, color),
    );
    ui.painter().text(
        rect.min + Vec2::new(40.0, rect.height() / 2.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(14.0, manrope(if selected { 600 } else { 400 })),
        color,
    );
    if count != 0 {
        ui.painter().text(
            rect.min + Vec2::new(188.0, rect.height() / 2.0),
            Align2::RIGHT_CENTER,
            count.to_string(),
            FontId::new(12.0, jetbrains(400)),
            TEXT_DIM.lerp_to_gamma(ACCENT_PRIMARY, selection),
        );
    }
    response
}

fn speed_cell_at(ui: &mut Ui, rect: Rect, snapshot: &Snapshot, x: f32) {
    ui.painter().text(
        rect.min + Vec2::new(x, 25.0),
        Align2::LEFT_TOP,
        if snapshot.dl == 0 {
            "↓ —".into()
        } else {
            format!("↓ {}", human_rate(snapshot.dl))
        },
        FontId::new(13.0, jetbrains(500)),
        if snapshot.dl == 0 {
            TEXT_DIM
        } else {
            TEXT_PRIMARY
        },
    );
    ui.painter().text(
        rect.min + Vec2::new(x, 45.0),
        Align2::LEFT_TOP,
        if snapshot.ul == 0 {
            "↑ —".into()
        } else {
            format!("↑ {}", human_rate(snapshot.ul))
        },
        FontId::new(11.0, jetbrains(400)),
        if snapshot.ul == 0 {
            TEXT_DIM
        } else {
            status_of(snapshot).color()
        },
    );
}

fn status_of(snapshot: &Snapshot) -> Status {
    match snapshot.state.as_str() {
        STATE_METADATA => Status::Metadata,
        STATE_CHECKING => Status::Checking,
        STATE_DOWNLOADING => Status::Downloading,
        STATE_SEEDING => Status::Seeding,
        STATE_PAUSED => Status::Paused,
        STATE_ERROR => Status::Error,
        _ if snapshot.paused => Status::Paused,
        _ => Status::Downloading,
    }
}

fn dashed_rect(ui: &mut Ui, rect: Rect, width: f32, color: Color32) {
    let dash = 12.0;
    let gap = 8.0;
    let radius = 28.0;
    let stroke = Stroke::new(width, color);
    for x in ((rect.left() + radius) as i32..(rect.right() - radius) as i32)
        .step_by((dash + gap) as usize)
    {
        let start = x as f32;
        let end = (start + dash).min(rect.right() - radius);
        for y in [rect.top(), rect.bottom()] {
            ui.painter()
                .line_segment([pos2(start, y), pos2(end, y)], stroke);
        }
    }
    for y in ((rect.top() + radius) as i32..(rect.bottom() - radius) as i32)
        .step_by((dash + gap) as usize)
    {
        let start = y as f32;
        let end = (start + dash).min(rect.bottom() - radius);
        for x in [rect.left(), rect.right()] {
            ui.painter()
                .line_segment([pos2(x, start), pos2(x, end)], stroke);
        }
    }
    let corners = [
        (pos2(rect.left() + radius, rect.top() + radius), 180.0),
        (pos2(rect.right() - radius, rect.top() + radius), 270.0),
        (pos2(rect.right() - radius, rect.bottom() - radius), 0.0),
        (pos2(rect.left() + radius, rect.bottom() - radius), 90.0),
    ];
    for (center, start_angle) in corners {
        for step in [0, 2, 4, 6, 8] {
            let a = (start_angle + step as f32 * 10.0).to_radians();
            let b = (start_angle + (step as f32 + 1.0) * 10.0).to_radians();
            let from = center + Vec2::new(a.cos() * radius, a.sin() * radius);
            let to = center + Vec2::new(b.cos() * radius, b.sin() * radius);
            ui.painter().line_segment([from, to], stroke);
        }
    }
}

fn plural(count: usize, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    if (11..=14).contains(&(count % 100)) {
        many
    } else {
        match count % 10 {
            1 => one,
            2..=4 => few,
            _ => many,
        }
    }
}

fn split_default_dir(path: &str) -> (String, String) {
    let path = Path::new(path);
    let drive = path
        .components()
        .next()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .filter(|part| part.contains(':'))
        .map(|part| format!("{part}/"))
        .unwrap_or_else(|| "C:/".into());
    let sub = path
        .strip_prefix(&drive)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    (drive, sub)
}

fn merge_node(roots: &mut BTreeMap<String, FileNode>, node: FileNode) {
    fn merge_into(parent: &mut FileNode, node: FileNode) {
        parent.size += node.size;
        parent.file_index = node.file_index.or(parent.file_index);
        for (name, child) in node.children {
            match parent.children.get_mut(&name) {
                Some(existing) => merge_into(existing, child),
                None => {
                    parent.children.insert(name, child);
                }
            }
        }
    }
    let mut wrapper = FileNode::default();
    merge_into(&mut wrapper, node);
    for (name, child) in wrapper.children {
        match roots.get_mut(&name) {
            Some(existing) => merge_into(existing, child),
            None => {
                roots.insert(name, child);
            }
        }
    }
}

pub const DESIGN_VIEWPORT: (f32, f32) = (OUTER_WIDTH, OUTER_HEIGHT);

impl MainWindow {
    fn settings_screen(&mut self, ui: &mut Ui) {
        let Some(mut settings) = self.settings_dialog.clone() else {
            self.screen = Screen::Main;
            return;
        };
        let origin = ui.max_rect().min + Vec2::new(0.0, TITLEBAR_HEIGHT);
        let window_size = ui.max_rect().size();
        let card_width = (window_size.x - 112.0) / 2.0;
        let buttons_y = window_size.y - 172.0;
        let card_height = buttons_y - 228.0;
        let mut action = None;
        if ui
            .put(
                Rect::from_min_size(origin + Vec2::new(40.0, 20.0), Vec2::new(104.0, 40.0)),
                |ui: &mut Ui| {
                    button_sized(
                        ui,
                        "Назад",
                        ButtonVariant::Secondary,
                        ButtonState::Default,
                        Vec2::new(104.0, 40.0),
                    )
                },
            )
            .clicked()
        {
            action = Some("back");
        }
        ui.painter().text(
            origin + Vec2::new(40.0, 76.0),
            Align2::LEFT_TOP,
            "Настройки",
            FontId::new(26.0, manrope(700)),
            TEXT_PRIMARY,
        );
        ui.painter().text(
            origin + Vec2::new(40.0, 114.0),
            Align2::LEFT_TOP,
            "Сохраняются между запусками. Порт и DHT применяются после перезапуска",
            FontId::new(13.0, manrope(400)),
            TEXT_SECONDARY,
        );
        glass_card(
            ui,
            Rect::from_min_size(
                origin + Vec2::new(40.0, 156.0),
                Vec2::new(card_width, card_height),
            ),
            &self.backdrop_blur,
            |ui: &mut Ui| general_settings_card(ui, &mut settings, self.engine.listen_port()),
        );
        glass_card(
            ui,
            Rect::from_min_size(
                origin + Vec2::new(72.0 + card_width, 156.0),
                Vec2::new(card_width, card_height),
            ),
            &self.backdrop_blur,
            |ui: &mut Ui| speed_settings_card(ui, &mut settings),
        );
        if ui
            .put(
                Rect::from_min_size(
                    origin + Vec2::new(window_size.x - 156.0, buttons_y),
                    Vec2::new(124.0, 44.0),
                ),
                |ui: &mut Ui| {
                    button_sized(
                        ui,
                        "Сохранить",
                        ButtonVariant::Primary,
                        ButtonState::Default,
                        Vec2::new(124.0, 44.0),
                    )
                },
            )
            .clicked()
        {
            action = Some("save");
        }
        if ui
            .put(
                Rect::from_min_size(
                    origin + Vec2::new(window_size.x - 296.0, buttons_y),
                    Vec2::new(128.0, 44.0),
                ),
                |ui: &mut Ui| {
                    button_sized(
                        ui,
                        "Отменить",
                        ButtonVariant::Secondary,
                        ButtonState::Default,
                        Vec2::new(128.0, 44.0),
                    )
                },
            )
            .clicked()
        {
            action = Some("back");
        }
        self.settings_dialog = Some(settings);
        match action {
            Some("save") => {
                let settings = self.settings_dialog.take().unwrap();
                self.engine.update_settings(settings);
                self.screen = Screen::Main;
            }
            Some("back") => {
                self.settings_dialog = None;
                self.screen = Screen::Main;
            }
            _ => {}
        }
    }

    fn show_add_dialog(&mut self, ctx: &eframe::egui::Context) {
        let Some(dialog) = &mut self.add_dialog else {
            return;
        };
        let fade = self.add_fade;
        let closing = dialog.closing;
        let mut open = true;
        let mut accept = false;
        let mut cancel = false;
        eframe::egui::Window::new("Настройка раздачи")
            .title_bar(false)
            .anchor(eframe::egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([640.0, 760.0])
            .frame(
                eframe::egui::Frame::window(&ctx.style_of(eframe::egui::Theme::Dark))
                    .multiply_with_opacity(fade),
            )
            .show(ctx, |ui: &mut Ui| {
                ui.set_opacity(fade);
                if closing {
                    ui.disable();
                }
                ui.label(text("Настройка раздачи", 20.0, 700, TEXT_PRIMARY));
                ui.add_space(4.0);
                let total: u64 = dialog.files.iter().map(|(_, size)| *size).sum();
                ui.label(text(
                    format!(
                        "{}, {} {}, всего {}",
                        dialog.title,
                        dialog.files.len(),
                        plural(dialog.files.len(), "файл", "файла", "файлов"),
                        human_size(total)
                    ),
                    13.0,
                    400,
                    TEXT_SECONDARY,
                ));
                ui.add_space(16.0);
                if dialog.files.len() > 1 {
                    ui.horizontal(|ui: &mut Ui| {
                        let visible = dialog.files.len().min(2000);
                        let selected = (0..visible)
                            .filter(|index| dialog.selected.contains(index))
                            .count();
                        if checkbox_with_state(
                            ui,
                            if selected == visible {
                                CheckState::Checked
                            } else if selected == 0 {
                                CheckState::Unchecked
                            } else {
                                CheckState::Indeterminate
                            },
                            "Файл",
                            true,
                        )
                        .clicked()
                        {
                            if selected == visible {
                                for index in 0..visible {
                                dialog.selected.remove(&index);
                            }
                            } else {
                                dialog.selected.extend(0..visible);
                            }
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui: &mut Ui| {
                            if ui
                                .add(
                                    eframe::egui::Label::new(text(
                                        "Выбрать все / Снять все",
                                        11.0,
                                        400,
                                        TEXT_SECONDARY,
                                    ))
                                    .sense(Sense::click()),
                                )
                                .clicked()
                            {
                                if selected == visible {
                                    for index in 0..visible {
                                dialog.selected.remove(&index);
                            }
                                } else {
                                    dialog.selected.extend(0..visible);
                                }
                            }
                        });
                    });
                    eframe::egui::ScrollArea::vertical().max_height(304.0).show(
                        ui,
                        |ui: &mut Ui| {
                            for node in dialog.roots.values() {
                                show_file_node(ui, node, &mut dialog.selected);
                            }
                            if dialog.files.len() > 2000 {
                                ui.label(text(
                                    format!(
                                        "… и ещё {} файлов — они добавляются без возможности исключения",
                                        dialog.files.len() - 2000
                                    ),
                                    11.0,
                                    400,
                                    TEXT_DIM,
                                ));
                            }
                        },
                    );
                    eframe::egui::Frame::new()
                        .fill(ACCENT_SOFT)
                        .stroke(Stroke::new(1.0, rgba(0x5CC8FF33)))
                        .corner_radius(10)
                        .inner_margin(eframe::egui::Margin::symmetric(12, 12))
                        .show(ui, |ui: &mut Ui| {
                            let count = dialog.selected.len();
                            ui.label(text(
                                format!(
                                    "Выбрано {} из {} {}, {} из {}",
                                    count,
                                    dialog.files.len(),
                                    plural(dialog.files.len(), "файла", "файлов", "файлов"),
                                    human_size(dialog.selected_size()),
                                    human_size(total)
                                ),
                                13.0,
                                400,
                                ACCENT_PRIMARY,
                            ));
                        });
                }
                ui.add_space(12.0);
                ui.label(text("Сохранить в", 11.0, 600, TEXT_DIM));
                path_controls(ui, &mut dialog.drive, &mut dialog.subdirectory);
                ui.add_space(20.0);
                checkbox(
                    ui,
                    &mut dialog.sequential,
                    "Последовательная загрузка, для видео",
                );
                ui.add_space(8.0);
                checkbox(ui, &mut dialog.start_now, "Начать загрузку сразу");
                ui.add_space(20.0);
                ui.separator();
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui: &mut Ui| {
                    if button_sized(
                        ui,
                        "Добавить",
                        ButtonVariant::Primary,
                        ButtonState::Default,
                        Vec2::new(100.0, 44.0),
                    )
                    .clicked()
                    {
                        accept = true;
                    }
                    ui.add_space(12.0);
                    if button_sized(
                        ui,
                        "Отмена",
                        ButtonVariant::Secondary,
                        ButtonState::Default,
                        Vec2::new(116.0, 44.0),
                    )
                    .clicked()
                    {
                        cancel = true;
                    }
                });
            });
        if accept && !closing {
            let result = self.engine.add_torrent_file_with_pause(
                &dialog.path,
                Some(dialog.save_path()),
                Some(dialog.skipped_files()),
                !dialog.start_now,
            );
            match result {
                Ok(hash) => {
                    if dialog.sequential {
                        self.engine.set_sequential(&hash, true);
                    }
                    self.status = "Добавлено".into();
                }
                Err(error) => {
                    self.error_dialog = Some(error.to_string());
                    self.error_dialog_closing = false;
                }
            }
            dialog.closing = true;
        } else if (!open || cancel) && !closing {
            dialog.closing = true;
        }
        if dialog.closing && self.add_fade <= 0.001 {
            self.add_dialog = None;
        }
    }

    fn show_magnet_dialog(&mut self, ctx: &eframe::egui::Context) {
        let Some(dialog) = &mut self.magnet_dialog else {
            return;
        };
        let fade = self.magnet_fade;
        let closing = dialog.closing;
        let mut open = true;
        let mut accept = false;
        let mut cancel = false;
        eframe::egui::Window::new("Добавить magnet-ссылку")
            .title_bar(false)
            .anchor(eframe::egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([560.0, 560.0])
            .frame(
                eframe::egui::Frame::window(&ctx.style_of(eframe::egui::Theme::Dark))
                    .inner_margin(eframe::egui::Margin::ZERO)
                    .multiply_with_opacity(fade),
            )
            .show(ctx, |ui: &mut Ui| {
                ui.set_opacity(fade);
                if closing {
                    ui.disable();
                }
                let origin = ui.max_rect().min;
                ui.set_min_size(Vec2::new(560.0, 560.0));
                ui.set_clip_rect(Rect::from_min_size(origin, Vec2::new(560.0, 560.0)));
                text_in_rect(
                    ui,
                    Rect::from_min_size(origin + Vec2::new(24.0, 24.0), Vec2::new(512.0, 30.0)),
                    "Добавить magnet-ссылку",
                    FontId::new(20.0, manrope(700)),
                    TEXT_PRIMARY,
                    0.0,
                    Align::Min,
                );
                text_in_rect(
                    ui,
                    Rect::from_min_size(origin + Vec2::new(24.0, 58.0), Vec2::new(512.0, 20.0)),
                    "Обязателен info-hash. Имя и трекеры берутся из ссылки",
                    FontId::new(13.0, manrope(400)),
                    TEXT_SECONDARY,
                    0.0,
                    Align::Min,
                );
                let input = Rect::from_min_size(
                    origin + Vec2::new(24.0, 92.0),
                    Vec2::new(512.0, 48.0),
                );
                ui.painter().rect_filled(input, 12.0, rgba(0xFFFFFF07));
                ui.painter().rect_stroke(
                    input,
                    12.0,
                    Stroke::new(1.0, rgba(0xFFFFFF12)),
                    StrokeKind::Inside,
                );
                ui.put(
                    Rect::from_min_size(input.min + Vec2::new(16.0, 17.0), Vec2::splat(14.0)),
                    |ui: &mut Ui| icon(ui, Icon::Link, 14.0, ACCENT_PRIMARY),
                );
                let uri_response = ui.put(
                    Rect::from_min_size(input.min + Vec2::new(44.0, 12.0), Vec2::new(440.0, 24.0)),
                    |ui: &mut Ui| {
                        ui.spacing_mut().interact_size.y = 24.0;
                        ui.add_sized(
                            Vec2::new(440.0, 24.0),
                            TextEdit::singleline(&mut dialog.uri)
                                .frame(eframe::egui::Frame::NONE)
                                .margin(eframe::egui::Margin::ZERO)
                                .align(Align2::LEFT_CENTER)
                                .font(FontId::new(12.0, jetbrains(400)))
                                .text_color(TEXT_SECONDARY)
                                .desired_width(440.0)
                                .hint_text("magnet:?xt=urn:btih:…"),
                        )
                    },
                );
                let focus = ui.ctx().animate_bool_with_time(
                    uri_response.id.with("focus"),
                    uri_response.has_focus(),
                    0.12,
                );
                if focus > 0.001 {
                    ui.painter().rect_stroke(
                        input,
                        12.0,
                        Stroke::new(1.0, ACCENT_PRIMARY.gamma_multiply(focus)),
                        StrokeKind::Inside,
                    );
                }
                if uri_response.changed() || uri_response.has_focus() {
                    dialog.error = None;
                }
                let meta = Rect::from_min_size(
                    origin + Vec2::new(24.0, 156.0),
                    Vec2::new(512.0, 96.0),
                );
                ui.painter().rect_filled(meta, 12.0, rgba(0xFFC24B14));
                ui.painter().rect_stroke(
                    meta,
                    12.0,
                    Stroke::new(1.0, rgba(0xFFC24B33)),
                    StrokeKind::Inside,
                );
                ui.put(
                    Rect::from_min_size(meta.min + Vec2::new(16.0, 16.0), Vec2::splat(14.0)),
                    |ui: &mut Ui| metadata_spinner(ui, 14.0, STATUS_AMBER),
                );
                text_in_rect(
                    ui,
                    Rect::from_min_size(meta.min + Vec2::new(42.0, 14.0), Vec2::new(450.0, 20.0)),
                    "Метаданные ещё не получены",
                    FontId::new(13.0, manrope(600)),
                    STATUS_AMBER,
                    0.0,
                    Align::Min,
                );
                ui.painter().text(
                    meta.min + Vec2::new(42.0, 38.0),
                    Align2::LEFT_TOP,
                    "Размер и список файлов появятся после получения информации от пиров.\nПуть и режим можно настроить сразу.",
                    FontId::new(12.0, manrope(400)),
                    TEXT_SECONDARY,
                );
                text_in_rect(
                    ui,
                    Rect::from_min_size(origin + Vec2::new(24.0, 272.0), Vec2::new(512.0, 16.0)),
                    "Сохранить в",
                    FontId::new(11.0, manrope(600)),
                    TEXT_DIM,
                    1.0,
                    Align::Min,
                );
                path_controls_at(
                    ui,
                    Rect::from_min_size(origin + Vec2::new(24.0, 294.0), Vec2::new(512.0, 44.0)),
                    &mut dialog.drive,
                    &mut dialog.subdirectory,
                );
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(Rect::from_min_size(
                            origin + Vec2::new(24.0, 360.0),
                            Vec2::new(440.0, 20.0),
                        ))
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui: &mut Ui| {
                        checkbox(
                            ui,
                            &mut dialog.sequential,
                            "Последовательная загрузка, для видео",
                        )
                    },
                );
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(Rect::from_min_size(
                            origin + Vec2::new(24.0, 396.0),
                            Vec2::new(440.0, 20.0),
                        ))
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui: &mut Ui| checkbox(ui, &mut dialog.start_now, "Начать загрузку сразу"),
                );
                if let Some(error) = &dialog.error {
                    let panel = Rect::from_min_size(
                        origin + Vec2::new(24.0, 436.0),
                        Vec2::new(512.0, 36.0),
                    );
                    ui.painter().rect_filled(panel, 10.0, rgba(0xFF6B6B14));
                    ui.painter().rect_stroke(
                        panel,
                        10.0,
                        Stroke::new(1.0, rgba(0xFF6B6B40)),
                        StrokeKind::Inside,
                    );
                    ui.put(
                        Rect::from_min_size(panel.min + Vec2::new(12.0, 11.0), Vec2::splat(14.0)),
                        |ui: &mut Ui| icon(ui, Icon::Error, 14.0, STATUS_RED),
                    );
                    text_in_rect(
                        ui,
                        Rect::from_min_size(panel.min + Vec2::new(38.0, 6.0), Vec2::new(460.0, 24.0)),
                        error,
                        FontId::new(12.0, manrope(400)),
                        STATUS_RED,
                        0.0,
                        Align::Min,
                    );
                }
                ui.painter().line_segment(
                    [origin + Vec2::new(24.0, 492.0), origin + Vec2::new(536.0, 492.0)],
                    Stroke::new(1.0, BORDER_SOFT),
                );
                if ui
                    .put(
                        Rect::from_min_size(origin + Vec2::new(308.0, 504.0), Vec2::new(116.0, 44.0)),
                        |ui: &mut Ui| {
                            button_sized(
                                ui,
                                "Отмена",
                                ButtonVariant::Secondary,
                                ButtonState::Default,
                                Vec2::new(116.0, 44.0),
                            )
                        },
                    )
                    .clicked()
                {
                    cancel = true;
                }
                if ui
                    .put(
                        Rect::from_min_size(origin + Vec2::new(436.0, 504.0), Vec2::new(100.0, 44.0)),
                        |ui: &mut Ui| {
                            button_sized(
                                ui,
                                "Добавить",
                                ButtonVariant::Primary,
                                if dialog.uri.trim().is_empty() || dialog.error.is_some() {
                                    ButtonState::Disabled
                                } else {
                                    ButtonState::Default
                                },
                                Vec2::new(100.0, 44.0),
                            )
                        },
                    )
                    .clicked()
                {
                    accept = true;
                }
            });
        if accept && !closing {
            let uri = dialog.uri.trim().to_string();
            match parse_magnet(&uri) {
                Ok((Some(_), _, _)) => {
                    let result = self.engine.add_magnet_with_pause(
                        &uri,
                        Some(dialog.save_path()),
                        None,
                        !dialog.start_now,
                    );
                    match result {
                        Ok(hash) => {
                            if dialog.sequential {
                                self.engine.set_sequential(&hash, true);
                            }
                            self.status = "Магнит добавлен".into();
                        }
                        Err(error) => {
                            self.error_dialog = Some(error.to_string());
                            self.error_dialog_closing = false;
                        }
                    }
                    dialog.closing = true;
                }
                Ok((None, _, _)) => {
                    dialog.error = Some("В ссылке нет info-hash. Добавление невозможно.".into());
                }
                Err(error) => dialog.error = Some(error.to_string()),
            }
        } else if (!open || cancel) && !closing {
            dialog.closing = true;
        }
        if dialog.closing && self.magnet_fade <= 0.001 {
            self.magnet_dialog = None;
        }
    }

    fn show_remove_dialog(&mut self, ctx: &eframe::egui::Context) {
        let Some((hashes, delete_files)) = &mut self.remove_dialog else {
            return;
        };
        let fade = self.remove_fade;
        let closing = self.remove_dialog_closing;
        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        eframe::egui::Window::new("Удалить раздачи")
            .title_bar(false)
            .anchor(eframe::egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([480.0, 400.0])
            .frame(
                eframe::egui::Frame::window(&ctx.style_of(eframe::egui::Theme::Dark))
                    .multiply_with_opacity(fade),
            )
            .show(ctx, |ui: &mut Ui| {
                ui.set_opacity(fade);
                if closing {
                    ui.disable();
                }
                ui.horizontal(|ui: &mut Ui| {
                    eframe::egui::Frame::new()
                        .fill(STATUS_RED.gamma_multiply(0.08))
                        .stroke(Stroke::new(1.0, STATUS_RED.gamma_multiply(0.2)))
                        .corner_radius(24)
                        .inner_margin(eframe::egui::Margin::same(14))
                        .show(ui, |ui: &mut Ui| {
                            icon(ui, Icon::Trash, 20.0, STATUS_RED);
                        });
                    ui.add_space(16.0);
                    ui.label(text(
                        format!(
                            "Удалить {} {}?",
                            hashes.len(),
                            plural(hashes.len(), "раздачу", "раздачи", "раздач")
                        ),
                        20.0,
                        700,
                        TEXT_PRIMARY,
                    ));
                });
                ui.add_space(20.0);
                ui.label(text(
                    "Раздачи будут удалены из списка вместе со служебными записями и сохранёнными .torrent-файлами.",
                    13.0,
                    400,
                    TEXT_SECONDARY,
                ));
                ui.add_space(20.0);
                checkbox(ui, delete_files, "Также удалить скачанные файлы с диска");
                ui.label(text(
                    "По умолчанию файлы сохраняются. Это действие нельзя отменить.",
                    12.0,
                    400,
                    TEXT_DIM,
                ));
                ui.add_space(48.0);
                ui.separator();
                ui.add_space(16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui: &mut Ui| {
                    if button_sized(
                        ui,
                        "Удалить",
                        ButtonVariant::DangerSolid,
                        ButtonState::Default,
                        Vec2::new(100.0, 44.0),
                    )
                    .clicked()
                    {
                        confirm = true;
                    }
                    ui.add_space(12.0);
                    if button_sized(
                        ui,
                        "Отмена",
                        ButtonVariant::Secondary,
                        ButtonState::Default,
                        Vec2::new(116.0, 44.0),
                    )
                    .clicked()
                    {
                        cancel = true;
                    }
                });
            });
        if confirm && !closing {
            for hash in hashes.iter() {
                self.engine.remove(hash, *delete_files);
            }
            self.remove_dialog_closing = true;
        } else if (!open || cancel) && !closing {
            self.remove_dialog_closing = true;
        }
        if self.remove_dialog_closing && self.remove_fade <= 0.001 {
            self.remove_dialog = None;
            self.remove_dialog_closing = false;
        }
    }

    fn show_error(&mut self, ctx: &eframe::egui::Context) {
        let Some(error) = self.error_dialog.clone() else {
            return;
        };
        let fade = self.error_fade;
        let closing = self.error_dialog_closing;
        let mut open = true;
        let mut dismiss = false;
        eframe::egui::Window::new("Не удалось добавить")
            .title_bar(false)
            .anchor(eframe::egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .frame(
                eframe::egui::Frame::window(&ctx.style_of(eframe::egui::Theme::Dark))
                    .multiply_with_opacity(fade),
            )
            .show(ctx, |ui: &mut Ui| {
                ui.set_opacity(fade);
                if closing {
                    ui.disable();
                }
                ui.label(text(error, 13.0, 400, TEXT_PRIMARY));
                ui.add_space(16.0);
                if button(ui, "OK", ButtonVariant::Secondary).clicked() {
                    dismiss = true;
                }
            });
        if (!open || dismiss) && !closing {
            self.error_dialog_closing = true;
        }
        if self.error_dialog_closing && self.error_fade <= 0.001 {
            self.error_dialog = None;
            self.error_dialog_closing = false;
        }
    }

    fn dropped_files(&mut self, ctx: &eframe::egui::Context) {
        let dropped: Vec<(Option<PathBuf>, Option<Vec<u8>>)> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| {
                    let path = file.path();
                    let path = (!path.as_os_str().is_empty()).then(|| path.to_path_buf());
                    let bytes = if path.is_none() {
                        file.bytes().ok()
                    } else {
                        None
                    };
                    (path, bytes)
                })
                .collect()
        });
        for (path, bytes) in dropped {
            if let Some(path) = path {
                if path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("torrent"))
                {
                    self.add_torrent_path(path, true);
                }
            }
            if let Some(bytes) = bytes {
                self.queue_magnet_text(&String::from_utf8_lossy(&bytes));
            }
        }
    }

    fn queue_magnet_text(&mut self, text: &str) {
        for line in text.lines().map(str::trim) {
            if line
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:?"))
            {
                self.add_magnet_interactive(line.to_owned(), true);
            }
        }
    }
}

fn glass_card(ui: &mut Ui, rect: Rect, blur: &BackdropBlur, content: impl FnOnce(&mut Ui)) {
    blur.paint(ui, rect, 20.0);
    ui.painter().rect_filled(rect, 16.0, SURFACE_PANEL);
    ui.painter().rect_stroke(
        rect,
        16.0,
        Stroke::new(1.0, BORDER_SOFT),
        StrokeKind::Inside,
    );
    ui.scope_builder(UiBuilder::new().max_rect(rect), content);
}

fn settings_label_with_help(ui: &mut Ui, position: eframe::egui::Pos2, label: &str, tooltip: &str) {
    let font = FontId::new(13.0, manrope(400));
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, TEXT_PRIMARY);
    let label_size = galley.size();
    ui.painter().galley(position, galley, TEXT_PRIMARY);
    help_icon_at(
        ui,
        position + Vec2::new(label_size.x + 16.0, label_size.y / 2.0),
        tooltip,
    );
}

fn general_settings_card(ui: &mut Ui, settings: &mut Settings, actual_port: u16) {
    let origin = ui.max_rect().min;
    let width = ui.max_rect().width();
    ui.painter().text(
        origin + Vec2::new(20.0, 20.0),
        Align2::LEFT_TOP,
        "Хранилище и сеть",
        FontId::new(15.0, manrope(600)),
        TEXT_PRIMARY,
    );
    ui.painter().text(
        origin + Vec2::new(20.0, 56.0),
        Align2::LEFT_TOP,
        "Папка загрузок по умолчанию",
        FontId::new(11.0, manrope(600)),
        TEXT_DIM,
    );
    let input_rect = Rect::from_min_size(
        origin + Vec2::new(20.0, 78.0),
        Vec2::new(width - 152.0, 44.0),
    );
    let input_response = ui.put(input_rect, |ui: &mut Ui| {
        ui.add(
            TextEdit::singleline(&mut settings.download_dir)
                .font(FontId::new(13.0, jetbrains(400))),
        )
    });
    let focus = ui.ctx().animate_bool_with_time(
        input_response.id.with("focus"),
        input_response.has_focus(),
        0.12,
    );
    if focus > 0.001 {
        ui.painter().rect_stroke(
            input_rect,
            12.0,
            Stroke::new(1.0, ACCENT_PRIMARY.gamma_multiply(focus)),
            StrokeKind::Inside,
        );
    }
    if ui
        .put(
            Rect::from_min_size(
                origin + Vec2::new(width - 120.0, 78.0),
                Vec2::new(100.0, 44.0),
            ),
            |ui: &mut Ui| {
                button_sized(
                    ui,
                    "Обзор",
                    ButtonVariant::Secondary,
                    ButtonState::Default,
                    Vec2::new(100.0, 44.0),
                )
            },
        )
        .clicked()
    {
        if let Some(path) = rfd::FileDialog::new()
            .set_directory(&settings.download_dir)
            .pick_folder()
        {
            settings.download_dir = path.to_string_lossy().into_owned();
        }
    }
    card_divider(ui, origin, 146.0);
    ui.painter().text(
        origin + Vec2::new(20.0, 168.0),
        Align2::LEFT_TOP,
        "Порт прослушивания, 1024–65535",
        FontId::new(13.0, manrope(400)),
        TEXT_PRIMARY,
    );
    ui.painter().text(
        origin + Vec2::new(20.0, 192.0),
        Align2::LEFT_TOP,
        format!("Фактически занят: {actual_port}, перезапуск обязателен"),
        FontId::new(11.0, jetbrains(400)),
        TEXT_DIM,
    );
    ui.put(
        Rect::from_min_size(
            origin + Vec2::new(width - 146.0, 164.0),
            Vec2::new(126.0, 40.0),
        ),
        |ui: &mut Ui| {
            ui.add(eframe::egui::DragValue::new(&mut settings.listen_port).range(1024..=65535))
        },
    );
    card_divider(ui, origin, 226.0);
    ui.painter().text(
        origin + Vec2::new(20.0, 248.0),
        Align2::LEFT_TOP,
        "Максимум пиров на торрент, 5–200",
        FontId::new(13.0, manrope(400)),
        TEXT_PRIMARY,
    );
    ui.put(
        Rect::from_min_size(
            origin + Vec2::new(width - 146.0, 244.0),
            Vec2::new(126.0, 40.0),
        ),
        |ui: &mut Ui| ui.add(eframe::egui::DragValue::new(&mut settings.max_peers).range(5..=200)),
    );
    card_divider(ui, origin, 306.0);
    settings_label_with_help(
        ui,
        origin + Vec2::new(20.0, 328.0),
        "Включить DHT, после перезапуска",
        "Помогает находить людей, у которых есть нужные файлы, даже если сервер торрента не отвечает.\n\nОбычно лучше оставить включённым. В некоторых закрытых торрентах эта функция не работает. Чтобы изменить настройку, перезапустите приложение.",
    );
    ui.painter().text(
        origin + Vec2::new(20.0, 352.0),
        Align2::LEFT_TOP,
        "Для private-торрентов DHT не используется",
        FontId::new(11.0, manrope(400)),
        TEXT_DIM,
    );
    ui.put(
        Rect::from_min_size(
            origin + Vec2::new(width - 64.0, 327.0),
            Vec2::new(44.0, 26.0),
        ),
        |ui: &mut Ui| toggle(ui, &mut settings.enable_dht),
    );
    settings_label_with_help(
        ui,
        origin + Vec2::new(20.0, 382.0),
        "MSE-шифрование протокола",
        "Помогает скрыть от интернет-провайдера, что именно вы скачиваете.\n\nЭто не делает вас анонимным и не заменяет VPN. Обычно лучше оставить включённым. Если другой клиент не поддерживает этот режим, PureTorrent попробует подключиться обычным способом.",
    );
    ui.put(
        Rect::from_min_size(
            origin + Vec2::new(width - 64.0, 377.0),
            Vec2::new(44.0, 26.0),
        ),
        |ui: &mut Ui| toggle(ui, &mut settings.encrypt),
    );
}

fn card_divider(ui: &mut Ui, origin: eframe::egui::Pos2, y: f32) {
    ui.painter().line_segment(
        [
            origin + Vec2::new(20.0, y),
            origin + Vec2::new(ui.max_rect().width() - 20.0, y),
        ],
        Stroke::new(1.0, BORDER_SOFT),
    );
}

fn speed_settings_card(ui: &mut Ui, settings: &mut Settings) {
    let origin = ui.max_rect().min;
    let width = ui.max_rect().width();
    ui.painter().text(
        origin + Vec2::new(20.0, 20.0),
        Align2::LEFT_TOP,
        "Лимиты скорости",
        FontId::new(15.0, manrope(600)),
        TEXT_PRIMARY,
    );
    ui.painter().text(
        origin + Vec2::new(20.0, 44.0),
        Align2::LEFT_TOP,
        "МБ/с, 0 — без лимита, максимум 1000",
        FontId::new(11.0, manrope(400)),
        TEXT_DIM,
    );
    speed_limit_at(
        ui,
        origin,
        "Загрузка",
        78.0,
        &mut settings.download_limit_kbs,
    );
    speed_limit_at(ui, origin, "Отдача", 146.0, &mut settings.upload_limit_kbs);
    card_divider(ui, origin, 210.0);
    ui.put(
        Rect::from_min_size(origin + Vec2::new(20.0, 232.0), Vec2::splat(14.0)),
        |ui: &mut Ui| icon(ui, Icon::Info, 14.0, TEXT_DIM),
    );
    let mut hint = eframe::egui::text::LayoutJob::single_section(
        "Лимиты применяются ко всем раздачам суммарно.\nЕсли порт занят, приложение пробует последующие порты и показывает фактически занятый в строке состояния.\nРаздача на паузе сохраняет прогресс и освобождает дескрипторы файлов.".into(),
        eframe::egui::text::TextFormat {
            font_id: FontId::new(12.0, manrope(400)),
            color: TEXT_SECONDARY,
            line_height: Some(18.0),
            ..Default::default()
        },
    );
    hint.wrap.max_width = width - 64.0;
    let galley = ui.painter().layout_job(hint);
    ui.painter()
        .galley(origin + Vec2::new(44.0, 232.0), galley, TEXT_SECONDARY);
    card_divider(ui, origin, 306.0);
    settings_label_with_help(
        ui,
        origin + Vec2::new(20.0, 328.0),
        "Пауза после завершения загрузки",
        "Когда все файлы будут скачаны, раздача автоматически остановится. Файлы останутся на компьютере, но другие люди не смогут скачивать их у вас. Так можно экономить интернет-трафик. Раздачу можно возобновить вручную.",
    );
    ui.painter().text(
        origin + Vec2::new(20.0, 352.0),
        Align2::LEFT_TOP,
        "Не раздавать файлы после полной загрузки",
        FontId::new(11.0, manrope(400)),
        TEXT_DIM,
    );
    ui.put(
        Rect::from_min_size(
            origin + Vec2::new(width - 64.0, 327.0),
            Vec2::new(44.0, 26.0),
        ),
        |ui: &mut Ui| toggle(ui, &mut settings.pause_on_complete),
    );
}

fn format_speed_limit(value_kbs: u64) -> String {
    format!("{:.1} МБ/с", value_kbs as f64 / 1024.0).replace('.', ",")
}

fn speed_limit_at(ui: &mut Ui, origin: eframe::egui::Pos2, label: &str, y: f32, value: &mut u64) {
    *value = (*value).min(MAX_SPEED_LIMIT_KBS);
    let width = ui.max_rect().width();
    let value_x = width - 244.0;
    text_in_rect(
        ui,
        Rect::from_min_size(origin + Vec2::new(20.0, y), Vec2::new(value_x - 40.0, 18.0)),
        label,
        FontId::new(13.0, manrope(400)),
        TEXT_SECONDARY,
        0.0,
        Align::Min,
    );
    text_in_rect(
        ui,
        Rect::from_min_size(origin + Vec2::new(value_x, y + 1.0), Vec2::new(116.0, 18.0)),
        &if *value == 0 {
            "Без лимита".into()
        } else {
            format_speed_limit(*value)
        },
        FontId::new(13.0, jetbrains(500)),
        TEXT_PRIMARY,
        0.0,
        Align::Max,
    );
    speed_slider(
        ui,
        Rect::from_min_size(
            origin + Vec2::new(20.0, y + 24.0),
            Vec2::new(width - 40.0, 16.0),
        ),
        value,
        label,
    );
}

fn path_controls(ui: &mut Ui, drive: &mut String, subdirectory: &mut String) {
    let rect = Rect::from_min_size(ui.cursor().min, Vec2::new(ui.available_width(), 44.0));
    ui.allocate_rect(rect, Sense::hover());
    path_controls_at(ui, rect, drive, subdirectory);
}

fn path_controls_at(ui: &mut Ui, rect: Rect, drive: &mut String, subdirectory: &mut String) {
    let path = if subdirectory.trim().is_empty() {
        drive.clone()
    } else {
        PathBuf::from(&*drive)
            .join(&*subdirectory)
            .to_string_lossy()
            .into_owned()
    };
    let response = ui.interact(rect, Id::unique("save-path"), Sense::click());
    let hover =
        ui.ctx()
            .animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.12);
    ui.painter().rect_filled(
        rect,
        12.0,
        SURFACE_PANEL.lerp_to_gamma(ACCENT_SOFT, hover * 0.6),
    );
    ui.painter().rect_stroke(
        rect,
        12.0,
        Stroke::new(1.0, BORDER_GLASS.lerp_to_gamma(ACCENT_PRIMARY, hover * 0.7)),
        StrokeKind::Inside,
    );
    ui.put(
        Rect::from_min_size(rect.min + Vec2::new(16.0, 15.0), Vec2::splat(14.0)),
        |ui: &mut Ui| icon(ui, Icon::Folder, 14.0, TEXT_SECONDARY),
    );
    text_in_rect(
        ui,
        Rect::from_min_size(
            rect.min + Vec2::new(44.0, 0.0),
            Vec2::new(rect.width() - 80.0, rect.height()),
        ),
        &path,
        FontId::new(13.0, jetbrains(400)),
        TEXT_PRIMARY,
        0.0,
        Align::Min,
    );
    ui.put(
        Rect::from_min_size(
            rect.min + Vec2::new(rect.width() - 32.0, 16.0),
            Vec2::splat(12.0),
        ),
        |ui: &mut Ui| icon(ui, Icon::ChevronDown, 12.0, TEXT_DIM),
    );
    if response.clicked() {
        let initial = if subdirectory.trim().is_empty() {
            PathBuf::from(&*drive)
        } else {
            PathBuf::from(&*drive).join(&*subdirectory)
        };
        if let Some(path) = rfd::FileDialog::new().set_directory(initial).pick_folder() {
            let (new_drive, new_sub) = split_default_dir(&path.to_string_lossy());
            *drive = new_drive;
            *subdirectory = new_sub;
        }
    }
}

fn show_file_node(ui: &mut Ui, node: &FileNode, selected: &mut BTreeSet<usize>) {
    show_file_node_inner(ui, node, selected, 0);
}

fn show_file_node_inner(
    ui: &mut Ui,
    node: &FileNode,
    selected: &mut BTreeSet<usize>,
    depth: usize,
) {
    let mut indices = Vec::new();
    node.indices(&mut indices);
    let count = indices
        .iter()
        .filter(|index| selected.contains(index))
        .count();
    let state = if count == indices.len() {
        CheckState::Checked
    } else if count == 0 {
        CheckState::Unchecked
    } else {
        CheckState::Indeterminate
    };
    let row = Rect::from_min_size(ui.cursor().min, Vec2::new(ui.available_width(), 40.0));
    ui.allocate_rect(row, Sense::hover());
    ui.painter().rect_filled(row, 0.0, rgba(0xFFFFFF04));
    ui.painter().line_segment(
        [row.left_bottom(), row.right_bottom()],
        Stroke::new(1.0, BORDER_SOFT),
    );
    let indent = depth as f32 * 26.0;
    if ui
        .put(
            Rect::from_min_size(row.min + Vec2::new(14.0, 11.0), Vec2::splat(18.0)),
            |ui: &mut Ui| checkbox_with_state(ui, state, "", true),
        )
        .clicked()
    {
        let select = count != indices.len();
        for index in indices {
            if select {
                selected.insert(index);
            } else {
                selected.remove(&index);
            }
        }
    }
    for level in 0..depth {
        let x = row.left() + 53.0 + level as f32 * 26.0;
        ui.painter().line_segment(
            [pos2(x, row.top()), pos2(x, row.bottom())],
            Stroke::new(1.0, rgba(0xFFFFFF14)),
        );
    }
    let folder = !node.children.is_empty();
    let expanded_id = Id::unique((&node.name, node.size, node.file_index));
    let expanded = ui
        .data(|data| data.get_temp::<bool>(expanded_id))
        .unwrap_or(true);
    if folder {
        ui.put(
            Rect::from_min_size(row.min + Vec2::new(44.0 + indent, 13.0), Vec2::splat(12.0)),
            |ui: &mut Ui| {
                icon(
                    ui,
                    if expanded {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    },
                    12.0,
                    TEXT_DIM,
                )
            },
        );
    }
    let glyph = if folder {
        if expanded {
            Icon::FolderOpen
        } else {
            Icon::Folder
        }
    } else {
        match Path::new(&node.name)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "mkv" | "mp4" | "avi" | "mov" => Icon::FileVideo,
            "zip" | "rar" | "7z" => Icon::FileZip,
            _ => Icon::FileText,
        }
    };
    ui.put(
        Rect::from_min_size(row.min + Vec2::new(68.0 + indent, 13.0), Vec2::splat(14.0)),
        |ui: &mut Ui| icon(ui, glyph, 14.0, TEXT_SECONDARY),
    );
    let name = if folder {
        format!("{}/", node.name)
    } else {
        node.name.clone()
    };
    let name_rect = Rect::from_min_size(
        row.min + Vec2::new(94.0 + indent, 8.0),
        Vec2::new(row.width() - 196.0 - indent, 20.0),
    );
    text_ellipsized(
        ui.painter(),
        name_rect.min,
        name_rect.width(),
        &name,
        FontId::new(13.0, manrope(400)),
        if state == CheckState::Unchecked {
            TEXT_SECONDARY
        } else {
            TEXT_PRIMARY
        },
    );
    ui.painter().text(
        row.min + Vec2::new(row.width() - 14.0, 10.0),
        Align2::RIGHT_TOP,
        human_size(node.size),
        FontId::new(12.0, jetbrains(400)),
        TEXT_SECONDARY,
    );
    if folder {
        let toggle_rect = Rect::from_min_max(
            row.min + Vec2::new(44.0 + indent, 0.0),
            pos2(row.right() - 104.0, row.bottom()),
        );
        if ui
            .interact(toggle_rect, expanded_id, Sense::click())
            .clicked()
        {
            ui.data_mut(|data| data.insert_temp(expanded_id, !expanded));
        }
        if expanded {
            for child in node.children.values() {
                show_file_node_inner(ui, child, selected, depth + 1);
            }
        }
    }
}

impl eframe::App for MainWindow {
    fn logic(&mut self, ctx: &eframe::egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(250));
        let size = ctx.content_rect().size();
        if size.x < APP_WIDTH || size.y < APP_HEIGHT {
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                size.x.max(APP_WIDTH),
                size.y.max(APP_HEIGHT),
            )));
        }
        if self.smoke && self.started.elapsed() > Duration::from_secs(6) {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        let refresh_interval = if self.engine.is_ready() {
            Duration::from_secs(1)
        } else {
            Duration::from_millis(50)
        };
        if self.last_refresh.elapsed() >= refresh_interval {
            self.refresh();
        }
        if std::env::var_os("PT_DEBUG").is_some()
            && self.last_debug.elapsed() >= Duration::from_secs(5)
        {
            for snapshot in self.engine.snapshot() {
                println!(
                    "[dbg] {:11} prog={:5.1}% peers={:3} seeds={:3} dl={:5}КБ/с err={}",
                    snapshot.state,
                    snapshot.progress * 100.0,
                    snapshot.peers,
                    snapshot.seeds,
                    snapshot.dl / 1024,
                    snapshot.error
                );
            }
            for debug in self.engine.debug_states() {
                println!(
                    "[int] {:28} {:11} адресов={:3} пиров={:3} трекер={}",
                    debug.name,
                    debug.state,
                    debug.addrs,
                    debug.peers,
                    if debug.tracker_error.is_empty() {
                        "ок"
                    } else {
                        &debug.tracker_error
                    }
                );
            }
            self.last_debug = Instant::now();
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.update_fades(&ctx);
        self.pump_inputs();
        eframe::egui::CentralPanel::default()
            .frame(eframe::egui::Frame::NONE)
            .show(ui, |ui: &mut Ui| self.show(ui));
        self.dropped_files(&ctx);
        self.show_add_dialog(&ctx);
        self.show_magnet_dialog(&ctx);
        self.show_remove_dialog(&ctx);
        self.show_error(&ctx);
        self.pump_inputs();
        if ctx.input(|input| input.key_pressed(eframe::egui::Key::Escape)) {
            if self.error_dialog.is_some() {
                self.error_dialog_closing = true;
            } else if self.remove_dialog.is_some() {
                self.remove_dialog_closing = true;
            } else if self.magnet_dialog.is_some() {
                if let Some(dialog) = &mut self.magnet_dialog {
                    dialog.closing = true;
                }
            } else if self.add_dialog.is_some() {
                if let Some(dialog) = &mut self.add_dialog {
                    dialog.closing = true;
                }
            } else if self.screen == Screen::Settings {
                self.settings_dialog = None;
                self.screen = Screen::Main;
            }
        }
        let main_shortcuts = self.screen == Screen::Main
            && self.add_dialog.is_none()
            && self.magnet_dialog.is_none()
            && self.remove_dialog.is_none()
            && self.error_dialog.is_none();
        let delete = main_shortcuts
            && !ctx.text_edit_focused()
            && ctx.input(|input| input.key_pressed(eframe::egui::Key::Delete));
        if delete && !self.selected.is_empty() {
            self.remove_dialog = Some((self.selected_hashes(), false));
        }
        let open = main_shortcuts
            && ctx.input(|input| input.modifiers.ctrl && input.key_pressed(eframe::egui::Key::O));
        if open {
            self.open_torrent_files();
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(gl) = gl {
            self.backdrop_blur.destroy(gl);
        }
        let _ = self.engine.stop_with_timeout(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bcode::{self, BValue};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "pure-torrent-ui-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_window() -> (TestDir, MainWindow) {
        let dir = TestDir::new();
        let engine = Engine::new(Some(dir.0.join("state"))).unwrap();
        (dir, MainWindow::new(engine, false))
    }

    fn torrent_file(dir: &Path, _byte: u8, name: &str) -> PathBuf {
        let info = BValue::Dict(BTreeMap::from([
            (b"name".to_vec(), BValue::Bytes(name.as_bytes().to_vec())),
            (b"piece length".to_vec(), BValue::Int(16_384)),
            (b"pieces".to_vec(), BValue::Bytes(vec![0; 20])),
            (b"length".to_vec(), BValue::Int(1)),
        ]));
        let meta = TorrentMeta::from_info_bytes(&bcode::encode(&info)).unwrap();
        let path = dir.join(format!("{name}.torrent"));
        fs::write(&path, meta.to_torrent_bytes()).unwrap();
        path
    }

    fn snapshot(hash: &str) -> Snapshot {
        Snapshot {
            hash: hash.into(),
            name: hash.into(),
            state: STATE_DOWNLOADING.into(),
            progress: 0.0,
            size: 0,
            total_size: 0,
            done: 0,
            dl: 0,
            ul: 0,
            peers: 0,
            seeds: 0,
            eta: -1,
            paused: false,
            sequential: false,
            save_path: String::new(),
            error: String::new(),
        }
    }

    #[test]
    fn speed_limits_are_displayed_in_megabytes() {
        assert_eq!(format_speed_limit(1024), "1,0 МБ/с");
        assert_eq!(format_speed_limit(2_992_424), "2922,3 МБ/с");
        assert_eq!(format_speed_limit(MAX_SPEED_LIMIT_KBS), "1000,0 МБ/с");
    }

    #[test]
    fn interactive_inputs_open_one_at_a_time() {
        let (dir, mut window) = test_window();
        let first = torrent_file(&dir.0, 1, "first");
        let second = torrent_file(&dir.0, 2, "second");
        window.add_torrent_path(first, true);
        window.add_torrent_path(second, true);
        assert!(window.error_dialog.is_none(), "{:?}", window.error_dialog);
        assert_eq!(window.add_dialog.as_ref().unwrap().title, "first");
        assert_eq!(window.pending_inputs.len(), 1);
        window.add_magnet_interactive(format!("magnet:?xt=urn:btih:{}", "03".repeat(20)), true);
        assert_eq!(window.pending_inputs.len(), 2);

        window.add_dialog = None;
        window.pump_inputs();
        assert_eq!(window.add_dialog.as_ref().unwrap().title, "second");
        assert_eq!(window.pending_inputs.len(), 1);
        window.add_dialog = None;
        window.pump_inputs();
        assert!(window.magnet_dialog.is_some());
        assert!(window.pending_inputs.is_empty());
    }

    #[test]
    fn shift_selection_covers_visible_range() {
        let (_dir, mut window) = test_window();
        window.visible_order = ["a", "b", "c", "d"].map(str::to_owned).into();
        window.select_row("b", Default::default());
        window.select_row(
            "d",
            eframe::egui::Modifiers {
                shift: true,
                ..Default::default()
            },
        );
        assert_eq!(
            window.selected,
            HashSet::from(["b".into(), "c".into(), "d".into()])
        );
        assert_eq!(window.selection_anchor.as_deref(), Some("b"));
        window.select_row(
            "a",
            eframe::egui::Modifiers {
                shift: true,
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(window.selected.len(), 4);
    }

    #[test]
    fn context_actions_keep_selected_group() {
        let (_dir, mut window) = test_window();
        window.snapshots = vec![snapshot("a"), snapshot("b"), snapshot("c")];
        window.selected = HashSet::from(["a".into(), "b".into()]);
        assert_eq!(window.context_hashes("a"), vec!["a", "b"]);
        assert_eq!(window.context_hashes("c"), vec!["c"]);
    }

    #[test]
    fn folder_selection_updates_all_descendants() {
        let files: Vec<(String, u64)> = vec![
            ("root/a".into(), 1),
            ("root/deep/b".into(), 2),
            ("other/c".into(), 3),
        ];
        let mut roots = BTreeMap::new();
        for (index, (path, size)) in files.iter().enumerate() {
            let parts: Vec<&str> = path.split('/').collect();
            let mut root = FileNode::default();
            root.insert(&parts, index, *size);
            merge_node(&mut roots, root);
        }
        let mut selected = BTreeSet::from([0, 1, 2]);
        let mut indices = Vec::new();
        roots["root"].indices(&mut indices);
        assert_eq!(indices, vec![0, 1]);
        for index in indices {
            selected.remove(&index);
        }
        assert_eq!(selected, BTreeSet::from([2]));
        assert_eq!(roots["root"].size, 3);
    }

    #[test]
    fn table_header_text_and_checkbox_share_vertical_axis() {
        let list = Rect::from_min_size(pos2(264.0, 204.0), Vec2::new(984.0, 548.0));
        let checkbox = table_header_cell(list, 12.0, 18.0);
        for (x, width) in [(44.0, 252.0), (414.0, 160.0), (600.0, 140.0)] {
            assert_eq!(
                table_header_cell(list, x, width).center().y,
                checkbox.center().y
            );
        }
    }

    #[test]
    fn table_columns_expand_with_available_width() {
        let base = TableColumns::new(984.0);
        let wide = TableColumns::new(1284.0);
        assert_eq!(wide.name, base.name);
        assert_eq!(wide.status - base.status, 300.0);
        assert_eq!(wide.speed - base.speed, 300.0);
        assert_eq!(wide.peers - base.peers, 300.0);
        assert_eq!(wide.eta - base.eta, 300.0);
        assert_eq!(wide.more - base.more, 300.0);
        assert_eq!(wide.track_width() - base.track_width(), 300.0);
        assert_eq!(wide.name_width() - base.name_width(), 300.0);
    }

    #[test]
    fn design_minimum_window_size_matches_kui() {
        assert_eq!(DESIGN_VIEWPORT, (1280.0, 820.0));
        assert_eq!((APP_WIDTH, APP_HEIGHT), (1280.0, 820.0));
        assert_eq!(TITLEBAR_HEIGHT, 64.0);
        assert_eq!(SIDEBAR_WIDTH, 232.0);
    }
}
