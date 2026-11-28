//! Скрипт SayoDevice из реплея (`sayo`).
//!
//! Реплей описывает таймлайн прыжков, а SayoDevice исполняет его вместо
//! phantom-тапов: один прыжок = один тап (`PRESS_MK` → пауза → `RELEASE_MK`),
//! пауза между тапами — дельта между отметками. Отметки берутся из того же
//! плана, по которому идёт `play`: блок `state`/`frames` даёт дельты в кадрах
//! от якоря и переводится по `fps` из шапки, миллисекундный план — как есть.
//!
//! Скрипт начинается постоянным блоком: ожидание загрузки уровня, отдельный
//! тап вне плана и пояснение к первой задержке. Значение первой задержки
//! задаётся аргументом команды (по умолчанию [`LEAD_MS`]).

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::replay::{build_plan, load_replay_md, Replay};

/// Ожидание загрузки уровня (первая `SLEEP_U16`) по умолчанию.
pub const LEAD_MS: u64 = 1000;
/// Верхняя граница одной `SLEEP_U16`: больше в команду не влезает.
const SLEEP_MAX: u64 = u16::MAX as u64;
/// Пояснение к первой задержке — часть скрипта, а не наш комментарий в коде.
const LEAD_NOTE: &str = "// задержка первого значения - загрузка уровня ~50 ms";

#[derive(Error, Debug)]
pub enum SayoError {
    #[error("{0}")]
    Replay(#[from] crate::replay::ReplayIoError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Plan(String),
}

/// Откуда взяты отметки прыжков.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SayoSource {
    /// Кадры от якоря, переведённые по `fps`.
    Frames,
    /// Готовые миллисекунды от старта уровня.
    Millis,
}

impl SayoSource {
    pub fn label(self) -> &'static str {
        match self {
            SayoSource::Frames => "кадры",
            SayoSource::Millis => "миллисекунды",
        }
    }
}

/// Что записали и что получилось.
#[derive(Debug, Clone, PartialEq)]
pub struct SayoReport {
    pub path: PathBuf,
    pub taps: usize,
    pub lead_ms: u64,
    pub press_ms: u64,
    /// Момент последнего тапа от начала скрипта.
    pub last_tap_ms: u64,
    pub source: SayoSource,
    pub fps: f64,
    pub overwrote: bool,
}

/// Файл скрипта рядом с реплеем: `<время>(N).md` → `<время>(N).txt`.
pub fn sidecar(replay_path: &Path) -> PathBuf {
    replay_path.with_extension("txt")
}

/// Отметки прыжков от старта скрипта в миллисекундах — в том же порядке, что
/// играет `play`. Кадры переводятся по `fps` шапки: 60 fps × 26 кадров = 433 мс.
pub fn plan_offsets_ms(replay: &Replay) -> Result<(Vec<u64>, SayoSource, f64), SayoError> {
    let fps = if replay.meta.fps.is_finite() && replay.meta.fps > 0.0 {
        replay.meta.fps
    } else {
        60.0
    };
    if !replay.ms_steps.is_empty() {
        let offsets = replay.ms_steps.iter().map(|v| (*v).max(0) as u64).collect();
        return Ok((offsets, SayoSource::Millis, fps));
    }
    let anchor = replay.anchor_frame.ok_or_else(|| {
        SayoError::Plan("в шапке нет anchor — прыжки не от чего отсчитывать".into())
    })?;
    let offsets: Vec<u64> = build_plan(&replay.events, anchor)
        .iter()
        .map(|step| (step.frame_delta as f64 * 1000.0 / fps).round() as u64)
        .collect();
    if offsets.is_empty() {
        return Err(SayoError::Plan("в реплее нет прыжков".into()));
    }
    Ok((offsets, SayoSource::Frames, fps))
}

/// Текст скрипта: постоянный блок, затем тапы по отметкам.
pub fn render(offsets: &[u64], lead_ms: u64, press_ms: u64) -> String {
    let press_ms = press_ms.max(1);
    let mut out: Vec<String> = Vec::with_capacity(offsets.len() * 4 + 6);
    push_tap(&mut out, lead_ms, press_ms);
    out.push("//".into());
    out.push(LEAD_NOTE.into());
    let mut prev = 0u64;
    for at in offsets {
        push_tap(&mut out, at.saturating_sub(prev), press_ms);
        prev = *at;
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

fn push_tap(out: &mut Vec<String>, gap_ms: u64, press_ms: u64) {
    push_sleep(out, gap_ms);
    out.push("PRESS_MK hidmouse_0".into());
    push_sleep(out, press_ms);
    out.push("RELEASE_MK hidmouse_0".into());
}

/// `SLEEP_U16` принимает до 65535 мс: длинная пауза режется на несколько
/// команд, сумма сохраняется. Нулевая пауза командой не пишется.
fn push_sleep(out: &mut Vec<String>, ms: u64) {
    let mut left = ms;
    while left > 0 {
        let chunk = left.min(SLEEP_MAX);
        out.push(format!("SLEEP_U16 {chunk}"));
        left -= chunk;
    }
}

/// Прочитать реплей и записать скрипт рядом с ним.
pub fn convert(replay_path: &Path, lead_ms: u64) -> Result<SayoReport, SayoError> {
    let replay = load_replay_md(replay_path)?;
    let (offsets, source, fps) = plan_offsets_ms(&replay)?;
    let press_ms = replay.meta.tap_down_ms.max(1);
    let text = render(&offsets, lead_ms, press_ms);
    let path = sidecar(replay_path);
    let overwrote = path.exists();
    fs::write(&path, text)?;
    Ok(SayoReport {
        path,
        taps: offsets.len(),
        lead_ms,
        press_ms,
        last_tap_ms: offsets.last().copied().unwrap_or(0),
        source,
        fps,
        overwrote,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{save_replay_md, Meta, ReplayEvent, SCHEMA};

    fn frame_replay(anchor: i64, jumps: &[i64]) -> Replay {
        let mut events = vec![ReplayEvent {
            frame: anchor,
            name: "first_hero_update".into(),
        }];
        events.extend(jumps.iter().map(|frame| ReplayEvent {
            frame: *frame,
            name: "jump".into(),
        }));
        Replay {
            meta: Meta {
                schema: SCHEMA,
                anchor: Some(format!("first_hero_update@{anchor}")),
                jumps: jumps.len(),
                ..Default::default()
            },
            events,
            anchor_frame: Some(anchor),
            anchor_kind: Some("first_hero_update".into()),
            ..Default::default()
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kot-tas-sayo-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn header_block_is_fixed() {
        let (offsets, source, _) = plan_offsets_ms(&frame_replay(2684, &[2710])).unwrap();
        assert_eq!(source, SayoSource::Frames);
        let text = render(&offsets, LEAD_MS, 1);
        let head: Vec<&str> = text.lines().take(6).collect();
        assert_eq!(
            head,
            [
                "SLEEP_U16 1000",
                "PRESS_MK hidmouse_0",
                "SLEEP_U16 1",
                "RELEASE_MK hidmouse_0",
                "//",
                LEAD_NOTE,
            ]
        );
    }

    #[test]
    fn frames_become_ms_from_anchor() {
        let (offsets, _, fps) = plan_offsets_ms(&frame_replay(2684, &[2710, 2724])).unwrap();
        assert_eq!(fps, 60.0);
        assert_eq!(offsets, vec![433, 667]);
        let expected = [
            "SLEEP_U16 1000",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "//",
            LEAD_NOTE,
            "SLEEP_U16 433",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 234",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
        ];
        assert_eq!(render(&offsets, LEAD_MS, 1), expected.join("\n") + "\n");
    }

    #[test]
    fn ms_plan_keeps_its_offsets() {
        let replay = Replay {
            ms_steps: vec![400, 900],
            ..Default::default()
        };
        let (offsets, source, _) = plan_offsets_ms(&replay).unwrap();
        assert_eq!(source, SayoSource::Millis);
        assert_eq!(offsets, vec![400, 900]);
        let text = render(&offsets, LEAD_MS, 1);
        assert!(text.contains("SLEEP_U16 400\nPRESS_MK"), "{text}");
        assert!(text.contains("SLEEP_U16 500\nPRESS_MK"), "{text}");
    }

    #[test]
    fn long_gap_is_split_into_u16_sleeps() {
        let text = render(&[70_000], 0, 1);
        assert!(
            text.contains("SLEEP_U16 65535\nSLEEP_U16 4465\nPRESS_MK"),
            "{text}"
        );
    }

    #[test]
    fn zero_gap_writes_no_sleep() {
        let text = render(&[0, 0], 0, 1);
        // Тап-блок в начале скрипта и два прыжка плана — по одной паузе на каждый.
        assert_eq!(text.matches("SLEEP_U16 1").count(), 3, "{text}");
        assert!(!text.contains("SLEEP_U16 0"), "{text}");
        assert_eq!(text.matches("PRESS_MK hidmouse_0").count(), 3, "{text}");
    }

    #[test]
    fn convert_writes_txt_next_to_replay() {
        let dir = temp_dir("convert");
        let md = dir.join("20260101-000001(1).md");
        save_replay_md(&md, &frame_replay(2684, &[2710])).unwrap();

        let report = convert(&md, LEAD_MS).unwrap();
        assert_eq!(report.taps, 1);
        assert_eq!(report.last_tap_ms, 433);
        assert_eq!(report.source, SayoSource::Frames);
        assert!(!report.overwrote);
        assert_eq!(report.path, dir.join("20260101-000001(1).txt"));
        assert_eq!(sidecar(&md), report.path);

        let text = fs::read_to_string(&report.path).unwrap();
        assert!(
            text.starts_with("SLEEP_U16 1000\nPRESS_MK hidmouse_0\n"),
            "{text}"
        );

        let again = convert(&md, 50).unwrap();
        assert!(again.overwrote);
        assert!(fs::read_to_string(&again.path)
            .unwrap()
            .starts_with("SLEEP_U16 50\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn md_with_state_becomes_script() {
        let md = r#"# base 199477120 — 2026-11-28T15:51:03Z

```yaml
schema: 1
base: 199477120
layout: 16f12745
fps: 60
tap_down_ms: 1
anchor: first_hero_update@2684
jumps: 2
```

## Эталон состояния на момент прыжка

```state
# frame px py ang vx vy av a0 b0 g80 g84
2684 434.5 120.25 0 2.2 0 0 0 0 1 0
2709 434.5 120.25 0 2.2 0 0 0 0 1 0
2723 434.5 110.75 0 2.2 -3.1 0 0 0 0 0
```
"#;
        let replay = crate::replay::parse_replay_md(Path::new("sample.md"), md).unwrap();
        let (offsets, source, _) = plan_offsets_ms(&replay).unwrap();
        assert_eq!(source, SayoSource::Frames);
        let expected = [
            "SLEEP_U16 1000",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "//",
            LEAD_NOTE,
            "SLEEP_U16 417",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 233",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
        ];
        assert_eq!(
            render(&offsets, LEAD_MS, replay.meta.tap_down_ms),
            expected.join("\n") + "\n"
        );
    }

    fn fixture(name: &str) -> Replay {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        load_replay_md(&path).unwrap()
    }

    #[test]
    fn recorded_fixture_of_frames_becomes_script() {
        let replay = fixture("recorded-20261128-130615.md");
        let (offsets, source, fps) = plan_offsets_ms(&replay).unwrap();
        assert_eq!(source, SayoSource::Frames);
        assert_eq!(fps, 60.0);
        assert_eq!(offsets, vec![2000, 2300, 3000, 3667, 5567, 5883, 6317]);
        let expected = [
            "SLEEP_U16 1000",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "//",
            LEAD_NOTE,
            "SLEEP_U16 2000",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 300",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 700",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 667",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 1900",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 316",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
            "SLEEP_U16 434",
            "PRESS_MK hidmouse_0",
            "SLEEP_U16 1",
            "RELEASE_MK hidmouse_0",
        ];
        assert_eq!(
            render(&offsets, LEAD_MS, replay.meta.tap_down_ms),
            expected.join("\n") + "\n"
        );
    }

    #[test]
    fn recorded_fixture_of_ms_plan_becomes_script() {
        let replay = fixture("recorded-ms-20261128-141951.md");
        let (offsets, source, _) = plan_offsets_ms(&replay).unwrap();
        assert_eq!(source, SayoSource::Millis);
        assert_eq!(offsets, vec![400]);
        assert!(render(&offsets, 50, 1).contains("\nSLEEP_U16 400\nPRESS_MK hidmouse_0\n"));
    }
}
