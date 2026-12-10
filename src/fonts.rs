//! Installs a system CJK font so Chinese interface text renders instead of empty boxes.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;

/// Key the CJK font is registered under inside egui.
const CJK_FONT_KEY: &str = "system-cjk";

/// CJK capable font files, tried in order. Windows entries are resolved inside the system font directory.
#[cfg(windows)]
const CJK_FONT_FILE_NAMES: [&str; 8] = [
    // Microsoft YaHei ships with every supported Windows install.
    "msyh.ttc",
    "simhei.ttf",
    "msyhbd.ttc",
    "simsun.ttc",
    "Deng.ttf",
    "simkai.ttf",
    "NotoSansSC-VF.ttf",
    "msjh.ttc",
];

/// CJK capable font files, tried in order.
#[cfg(not(windows))]
const CJK_FONT_FILE_NAMES: [&str; 6] = [
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/arphic/uming.ttc",
];

/// Adds a CJK font as a fallback for both text families, keeping the bundled fonts primary.
pub fn install_chinese_font(context: &egui::Context) {
    let Some(font_bytes) = load_first_available_font() else {
        return;
    };

    let mut definitions = egui::FontDefinitions::default();
    definitions.font_data.insert(
        CJK_FONT_KEY.to_owned(),
        Arc::new(egui::FontData::from_owned(font_bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        definitions
            .families
            .entry(family)
            .or_default()
            .push(CJK_FONT_KEY.to_owned());
    }
    context.set_fonts(definitions);
}

/// Reads the first CJK font that exists on this machine.
fn load_first_available_font() -> Option<Vec<u8>> {
    candidate_font_paths()
        .into_iter()
        .find_map(|path| std::fs::read(&path).ok())
}

/// Absolute paths of the fonts to try, from most to least preferred.
fn candidate_font_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let font_directory = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .map(|windows_directory| windows_directory.join("Fonts"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\Fonts"));
        CJK_FONT_FILE_NAMES
            .iter()
            .map(|file_name| font_directory.join(file_name))
            .collect()
    }
    #[cfg(not(windows))]
    {
        CJK_FONT_FILE_NAMES.iter().map(PathBuf::from).collect()
    }
}
