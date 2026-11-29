//! Превью кадра базы в консоли.
//!
//! Терминалу отдаётся сама картинка, если он умеет её принимать:
//! * kitty graphics (`ESC _ G … ESC \`) — kitty, ghostty, WezTerm;
//! * iTerm2/WezTerm inline image (`OSC 1337;File=inline=1`) — iTerm2, WezTerm,
//!   VS Code terminal;
//! * sixel (кодирует ImageMagick или `img2sixel`) — foot, mlterm, mintty,
//!   contour, Konsole, xterm.
//!
//! ASCII через `img2txt` остаётся явным режимом `ascii`: это приближение, а не
//! картинка, поэтому по умолчанию он не включается. Режимы:
//! `auto` (по переменным окружения), `kitty`, `iterm`, `sixel`, `ascii`, `off`;
//! `true`/`false` в конфиге понимаются как `auto`/`off`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

/// Размер превью в знакоместах: арена 896×448 — это 2:1, знакоместо вдвое выше,
/// чем шире, поэтому 40×10 сохраняет пропорции.
pub const PREVIEW_COLS: u16 = 40;
pub const PREVIEW_ROWS: u16 = 10;
/// Во сколько пикселей ужимать кадр перед отправкой в терминал: 2 МБ PNG в
/// base64 — это мегабайты escape-последовательностей на каждый вариант.
const SCALED_PIXELS: &str = "320x160";
const ASCII_TOOL: &str = "img2txt";
const SIXEL_TOOL: &str = "img2sixel";

/// Значение `replays.preview` в конфиге: `true`/`false` или имя режима.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum PreviewSetting {
    Flag(bool),
    Mode(String),
}

impl Default for PreviewSetting {
    fn default() -> Self {
        PreviewSetting::Flag(true)
    }
}

impl PreviewSetting {
    /// Режим строкой: `true` — `auto`, `false` — `off`.
    pub fn as_mode(&self) -> &str {
        match self {
            PreviewSetting::Flag(true) => "auto",
            PreviewSetting::Flag(false) => "off",
            PreviewSetting::Mode(mode) => mode,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Kitty,
    Iterm,
    Sixel,
    Ascii,
    Off,
}

impl Mode {
    /// Имя режима → режим. Неизвестное имя считается `auto`: конфиг не должен
    /// ломать запуск из-за опечатки.
    pub fn resolve(name: &str) -> Mode {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "no" | "0" | "false" => Mode::Off,
            "ascii" | "text" => Mode::Ascii,
            "kitty" => Mode::Kitty,
            "iterm" | "iterm2" | "osc1337" => Mode::Iterm,
            "sixel" => Mode::Sixel,
            _ => Mode::detect(),
        }
    }

    /// Что умеет текущий терминал. Решается по переменным окружения: спрашивать
    /// терминал нажатием клавиш в TUI нельзя.
    fn detect() -> Mode {
        let env = |key: &str| std::env::var(key).unwrap_or_default();
        let term = env("TERM").to_ascii_lowercase();
        let program = env("TERM_PROGRAM").to_ascii_lowercase();
        if !env("KITTY_WINDOW_ID").is_empty() || term.contains("kitty") || term.contains("ghostty") {
            return Mode::Kitty;
        }
        if matches!(program.as_str(), "wezterm" | "iterm.app" | "vscode")
            || !env("ITERM_SESSION_ID").is_empty()
            || env("LC_TERMINAL").to_ascii_lowercase().contains("iterm")
        {
            return Mode::Iterm;
        }
        let sixel_term = term.contains("sixel")
            || !env("KONSOLE_VERSION").is_empty()
            || matches!(
                term.as_str(),
                "foot" | "foot-extra" | "mlterm" | "mintty" | "contour" | "yaft-256color"
            );
        let sixel_encoder =
            tool_exists(SIXEL_TOOL) || tool_exists("magick") || tool_exists("convert");
        if sixel_term && sixel_encoder {
            return Mode::Sixel;
        }
        Mode::Off
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Kitty => "kitty",
            Mode::Iterm => "iterm",
            Mode::Sixel => "sixel",
            Mode::Ascii => "ascii",
            Mode::Off => "off",
        }
    }

    /// Картинка (а не текст): такие строки нельзя сдвигать отступом.
    pub fn is_image(self) -> bool {
        matches!(self, Mode::Kitty | Mode::Iterm | Mode::Sixel)
    }
}

/// Кэш кадров: один PNG часто общий у нескольких вариантов, а рендер — это
/// внешний процесс и десятки килобайт base64.
pub struct Previews {
    mode: Mode,
    /// Превью разрешено конфигом (не `off`): подпись с именем файла печатается
    /// даже когда терминал картинки не умеет — иначе непонятно, что включать.
    wanted: bool,
    cache: HashMap<PathBuf, Option<Vec<String>>>,
}

impl Previews {
    pub fn new(setting: &PreviewSetting) -> Self {
        let mode = Mode::resolve(setting.as_mode());
        let wanted = !matches!(
            setting.as_mode().trim().to_ascii_lowercase().as_str(),
            "off" | "none" | "no" | "0"
        );
        Self {
            mode,
            wanted,
            cache: HashMap::new(),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Превью разрешено конфигом: список печатает подпись и путь к кадру.
    pub fn wanted(&self) -> bool {
        self.wanted
    }

    /// Терминал действительно примет картинку.
    pub fn renders(&self) -> bool {
        self.mode != Mode::Off
    }

    pub fn is_image(&self) -> bool {
        self.mode.is_image()
    }

    /// Строки превью (для картинки — ровно одна, с escape-последовательностями)
    /// либо `None`, если показать нечего.
    pub fn lines(&mut self, png: &Path) -> Option<Vec<String>> {
        if self.mode == Mode::Off {
            return None;
        }
        if let Some(cached) = self.cache.get(png) {
            return cached.clone();
        }
        let rendered = render(self.mode, png);
        self.cache.insert(png.to_path_buf(), rendered.clone());
        rendered
    }
}

fn render(mode: Mode, png: &Path) -> Option<Vec<String>> {
    match mode {
        Mode::Kitty => Some(vec![kitty_payload(png)?]),
        Mode::Iterm => Some(vec![iterm_payload(png)?]),
        Mode::Sixel => Some(vec![sixel_payload(png)?]),
        Mode::Ascii => ascii_lines(png),
        Mode::Off => None,
    }
}

/// PNG, ужатый до [`SCALED_PIXELS`]; без ImageMagick отправляем как есть.
fn scaled_png(png: &Path) -> Option<Vec<u8>> {
    for tool in ["magick", "convert"] {
        if !tool_exists(tool) {
            continue;
        }
        let Ok(output) = Command::new(tool)
            .arg(png)
            .args(["-resize", SCALED_PIXELS, "png:-"])
            .output()
        else {
            continue;
        };
        if output.status.success() && !output.stdout.is_empty() {
            return Some(output.stdout);
        }
    }
    std::fs::read(png).ok()
}

fn kitty_payload(png: &Path) -> Option<String> {
    let data = base64(&scaled_png(png)?);
    let mut out = String::with_capacity(data.len() + data.len() / 4096 * 32 + 64);
    let mut rest = data.as_str();
    let mut first = true;
    while !rest.is_empty() {
        let take = rest.len().min(4096);
        let (part, tail) = rest.split_at(take);
        let more = if tail.is_empty() { 0 } else { 1 };
        if first {
            out.push_str(&format!(
                "\x1b_Gf=100,a=T,c={PREVIEW_COLS},r={PREVIEW_ROWS},m={more};"
            ));
            first = false;
        } else {
            out.push_str(&format!("\x1b_Gm={more};"));
        }
        out.push_str(part);
        out.push_str("\x1b\\");
        rest = tail;
    }
    out.push('\n');
    Some(out)
}

fn iterm_payload(png: &Path) -> Option<String> {
    let data = base64(&scaled_png(png)?);
    Some(format!(
        "\x1b]1337;File=inline=1;width={PREVIEW_COLS};height={PREVIEW_ROWS};preserveAspectRatio=1:{data}\x07\n"
    ))
}

fn sixel_payload(png: &Path) -> Option<String> {
    // ImageMagick кодирует sixel сам и не зависит от tty: `img2sixel` молча
    // ничего не пишет, если stdout не терминал (проверено на 1.10.5).
    for tool in ["magick", "convert"] {
        if !tool_exists(tool) {
            continue;
        }
        let Ok(output) = Command::new(tool)
            .arg(png)
            .args(["-resize", "320x", "sixel:-"])
            .output()
        else {
            continue;
        };
        if output.status.success() && !output.stdout.is_empty() {
            return Some(finish_sixel(&output.stdout));
        }
    }
    let width = SCALED_PIXELS.split('x').next().unwrap_or("320");
    let output = Command::new(SIXEL_TOOL)
        .args(["-w", width])
        .arg(png)
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    Some(finish_sixel(&output.stdout))
}

fn finish_sixel(raw: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(raw).into_owned();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn ascii_lines(png: &Path) -> Option<Vec<String>> {
    let output = Command::new(ASCII_TOOL)
        .args([
            "-W",
            &PREVIEW_COLS.to_string(),
            "-H",
            &PREVIEW_ROWS.to_string(),
            "-d",
            "none",
            "-f",
            "utf8",
        ])
        .arg(png)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<String> = text
        .lines()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect();
    let has_pixels = lines.iter().any(|line| !line.trim().is_empty());
    has_pixels.then_some(lines)
}

fn tool_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// Base64 без зависимостей: терминальные протоколы принимают только его.
fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_png() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("analysis")
            .join("kot2.png")
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn mode_names_resolve_without_env_magic() {
        // Явные имена не зависят от окружения — в отличие от `auto`.
        assert_eq!(Mode::resolve("off"), Mode::Off);
        assert_eq!(Mode::resolve("FALSE"), Mode::Off);
        assert_eq!(Mode::resolve("ascii"), Mode::Ascii);
        assert_eq!(Mode::resolve("kitty"), Mode::Kitty);
        assert_eq!(Mode::resolve("iterm2"), Mode::Iterm);
        assert_eq!(Mode::resolve("sixel"), Mode::Sixel);
        // Опечатка не ломает запуск: неизвестное имя — это auto.
        let typo = Mode::resolve("kittyy");
        assert!(matches!(typo, Mode::Off | Mode::Kitty | Mode::Iterm | Mode::Sixel));
    }

    #[test]
    fn config_flag_maps_to_auto_and_off() {
        assert_eq!(PreviewSetting::Flag(true).as_mode(), "auto");
        assert_eq!(PreviewSetting::Flag(false).as_mode(), "off");
        assert_eq!(PreviewSetting::Mode("sixel".into()).as_mode(), "sixel");
        // `auto` зависит от терминала: здесь важно только, что это валидный режим.
        let auto = Mode::resolve(PreviewSetting::default().as_mode());
        assert!(matches!(
            auto,
            Mode::Off | Mode::Kitty | Mode::Iterm | Mode::Sixel
        ));
        assert!(!auto.is_image() || matches!(auto, Mode::Kitty | Mode::Iterm | Mode::Sixel));
    }

    #[test]
    fn kitty_payload_is_chunked_below_the_escape_limit() {
        let png = temp_png();
        if !png.exists() {
            return;
        }
        let Some(payload) = kitty_payload(&png) else {
            return;
        };
        assert!(payload.contains("\x1b_Gf=100,a=T"), "первый чанк с параметрами");
        for chunk in payload.split("\x1b_G").skip(1) {
            let data = chunk.split(';').nth(1).unwrap_or("");
            let data = data.trim_end_matches("\x1b\\").trim_end_matches('\n');
            assert!(data.len() <= 4096, "чанк длиннее лимита: {}", data.len());
        }
        assert!(payload.ends_with('\n'));
    }

    #[test]
    fn iterm_payload_declares_inline_file() {
        let png = temp_png();
        if !png.exists() {
            return;
        }
        let payload = iterm_payload(&png).expect("картинка кодируется");
        assert!(payload.starts_with("\x1b]1337;File=inline=1"), "{payload:.40}");
        assert!(payload.contains("preserveAspectRatio=1:"));
        assert!(payload.ends_with("\x07\n"));
    }

    #[test]
    fn sixel_payload_is_real_dcs_data() {
        let png = temp_png();
        let has_encoder = tool_exists("magick") || tool_exists("convert") || tool_exists(SIXEL_TOOL);
        if !png.exists() || !has_encoder {
            return;
        }
        let payload = sixel_payload(&png).expect("sixel кодируется");
        assert!(payload.starts_with("\x1bP"), "нет DCS-заголовка: {:?}", &payload[..8.min(payload.len())]);
        assert!(payload.ends_with('\n'));
    }

    #[test]
    fn missing_file_renders_nothing() {
        let mut previews = Previews::new(&PreviewSetting::Mode("kitty".into()));
        assert!(previews.renders());
        assert!(previews.lines(Path::new("/nonexistent/kot-tas-preview.png")).is_none());
    }

    #[test]
    fn off_never_renders() {
        let mut previews = Previews::new(&PreviewSetting::Flag(false));
        assert!(!previews.wanted() && !previews.renders());
        assert!(previews.lines(Path::new("/nonexistent/kot-tas-preview.png")).is_none());
    }
}
