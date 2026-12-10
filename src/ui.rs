//! Графический интерфейс PureTorrent на egui.

mod blur;
mod screens;
pub mod theme;
pub mod widgets;

pub use screens::{DESIGN_VIEWPORT, MainWindow};

use eframe::egui;

pub fn human_size(n: u64) -> String {
    let mut n = n as f64;
    for unit in ["Б", "КБ", "МБ", "ГБ", "ТБ"] {
        if n < 1024.0 || unit == "ТБ" {
            return if unit == "Б" {
                format!("{} {unit}", n as u64)
            } else {
                format!("{n:.1} {unit}").replace('.', ",")
            };
        }
        n /= 1024.0;
    }
    unreachable!()
}

pub fn human_rate(n: u64) -> String {
    format!("{}/с", human_size(n))
}

pub fn eta_str(seconds: i64) -> String {
    if seconds < 0 {
        return "—".into();
    }
    if seconds == 0 {
        return "0 с".into();
    }
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    let seconds = seconds % 60;
    if hours != 0 {
        format!("{hours} ч {minutes} мин")
    } else if minutes != 0 {
        format!("{minutes} мин")
    } else {
        format!("{seconds} с")
    }
}

pub fn apply_dark_theme(ctx: &egui::Context) {
    theme::apply(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_formats_match_python() {
        assert_eq!(human_size(0), "0 Б");
        assert_eq!(human_size(1023), "1023 Б");
        assert_eq!(human_size(1100), "1,1 КБ");
        assert_eq!(human_rate(1500), "1,5 КБ/с");
        assert_eq!(eta_str(-1), "—");
        assert_eq!(eta_str(3661), "1 ч 1 мин");
        assert_eq!(eta_str(61), "1 мин");
    }
}
