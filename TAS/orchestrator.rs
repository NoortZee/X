use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use thiserror::Error;

use crate::config::{Config, OrchestratorConfig};
use crate::frida_agent::{AgentError, PlayState, TasAgent};
use crate::phantom::PhantomBridge;
use crate::replay::{build_plan, find_anchor, PlanStep, Replay};

pub const OVERSHOOT_TOLERANCE: i64 = 10;
/// Насколько близко к якорю первый прыжок ещё считается «нулевым кадром»:
/// цель наступает не позже кадра, в котором хост узнаёт якорь, поэтому обычным
/// тапом её не достать. Такой шаг выполняет пара тапов (старт уровня + прыжок).
pub const ZERO_FRAME_MAX_DELTA: i64 = 1;
pub const MISSED: i64 = -99999;

#[derive(Error, Debug)]
pub enum ReplayError {
    #[error("replay error: {0}")]
    Msg(String),
    #[error("agent error: {0}")]
    Agent(#[from] AgentError),
    #[error("aborted by user (Ctrl+C)")]
    Aborted,
}

/// Per-jump outcome: only what the report and the console line actually read.
#[derive(Debug, Clone)]
pub struct FireRecord {
    pub frame_error: i64,
    pub tap_ack_ms: f64,
    pub tap_count: u32,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct FrameErrorStats {
    pub min: Option<i64>,
    pub med: Option<f64>,
    pub max: Option<i64>,
    pub abs_med: Option<f64>,
    pub abs_max: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct TapStatsMs {
    pub min: f64,
    pub med: f64,
    pub max: f64,
}

/// Отклонение фактического тапа от целевого времени для планов в миллисекундах.
#[derive(Debug, Clone)]
pub struct MsStats {
    pub min: f64,
    pub med: f64,
    pub max: f64,
}

#[derive(Debug, Clone)]
pub struct PlayReport {
    pub jumps_planned: usize,
    pub jumps_fired: usize,
    pub jumps_missed: usize,
    pub covered_by_user_tap: usize,
    pub retries: usize,
    pub wall_limit_s: Option<f64>,
    pub frame_error_stats: FrameErrorStats,
    pub tap_stats_ms: TapStatsMs,
    pub verify_body_frames: Value,
    pub elapsed_s: f64,
    /// Заполнено только для планов, заданных временем (`+400ms`).
    pub ms_stats: Option<MsStats>,
}

pub fn effective_wall_timeout(configured_raw: Option<f64>, nominal_fps: f64, plan: &[PlanStep]) -> Option<f64> {
    let configured = configured_raw?;
    if !configured.is_finite() || configured <= 0.0 {
        return None;
    }
    if plan.is_empty() || nominal_fps <= 0.0 {
        return Some(configured);
    }
    let last_delta = plan.last().map(|s| s.frame_delta.max(0)).unwrap_or(0) as f64;
    let est = last_delta / nominal_fps;
    let adaptive = est * 1.5 + 60.0;
    let effective = configured.max(adaptive);
    if effective > configured {
        eprintln!(
            "WARN orch: wall_timeout_s={configured:.0}s < plan duration est {est:.0}s (last delta={last_delta:.0} @ {nominal_fps:.0} fps) — auto-raising to {effective:.0}s"
        );
    }
    Some(effective)
}


/// Первый шаг плана, который обычным путём не достать (`delta <= 1`).
pub fn needs_bootstrap(plan: &[PlanStep]) -> Option<PlanStep> {
    plan.first()
        .filter(|step| step.frame_delta <= ZERO_FRAME_MAX_DELTA)
        .cloned()
}

/// Пауза между стартовым тапом и прыжком: герой обновляется через кадр после
/// разморозки, поэтому по умолчанию `(1 + delta)` кадров. Период кадра берётся
/// измеренный (`frame_ms`), а если измерить не удалось — номинальный; явное
/// `zero_frame_gap_ms` в конфиге важнее автоматики.
pub fn zero_frame_gap_ms(o: &OrchestratorConfig, delta: i64, frame_ms: f64) -> f64 {
    if o.zero_frame_gap_ms > 0.0 {
        return o.zero_frame_gap_ms;
    }
    let frame = if frame_ms.is_finite() && frame_ms > 1.0 {
        frame_ms
    } else {
        1000.0 / o.nominal_fps.max(1.0)
    };
    (1 + delta.max(0)) as f64 * frame
}

/// Живой период кадра: два опроса счётчика с паузой 30 мс. Нужен стартовому
/// тапу «нулевой кадр»: пауза считается в кадрах игры, а не по номинальному FPS.
fn measure_frame_ms(agent: &mut TasAgent<'_>) -> Option<f64> {
    let first = agent.play_state().ok()?.frame?;
    let t0 = Instant::now();
    thread::sleep(Duration::from_millis(30));
    let second = agent.play_state().ok()?.frame?;
    let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if second <= first {
        return None;
    }
    let ms = dt_ms / (second - first) as f64;
    (ms.is_finite() && (1.0..200.0).contains(&ms)).then_some(ms)
}

fn median_i64(vals: &[i64]) -> Option<f64> {
    if vals.is_empty() {
        return None;
    }
    let mut s = vals.to_vec();
    s.sort_unstable();
    let mid = s.len() / 2;
    if s.len() % 2 == 1 {
        Some(s[mid] as f64)
    } else {
        Some((s[mid - 1] + s[mid]) as f64 / 2.0)
    }
}

fn median_f64(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let mid = s.len() / 2;
    if s.len() % 2 == 1 {
        s[mid]
    } else {
        (s[mid - 1] + s[mid]) / 2.0
    }
}

pub struct Orchestrator<'c> {
    cfg: &'c Config,
    replay: &'c Replay,
    tap_x: i32,
    tap_y: i32,
    jc_baseline: Option<u64>,
}

impl<'c> Orchestrator<'c> {
    pub fn new(cfg: &'c Config, replay: &'c Replay) -> Result<Self, ReplayError> {
        let (tap_x, tap_y) = cfg
            .tap
            .resolve(&cfg.screen)
            .map_err(|e| ReplayError::Msg(e.to_string()))?;
        Ok(Self {
            cfg,
            replay,
            tap_x,
            tap_y,
            jc_baseline: None,
        })
    }

    pub fn run(
        &mut self,
        agent: &mut TasAgent<'_>,
        phantom: &mut PhantomBridge,
        aborted: &AtomicBool,
    ) -> Result<PlayReport, ReplayError> {
        let (anchor_kind, anchor_rec) = find_anchor(&self.replay.events, &self.replay.body_frames)
            .ok_or_else(|| ReplayError::Msg("no anchor".into()))?;
        let plan = build_plan(&self.replay.events, anchor_rec);
        let ms_plan: Vec<i64> = self.replay.ms_steps.clone();
        if plan.is_empty() && ms_plan.is_empty() {
            return Err(ReplayError::Msg("no jumps".into()));
        }

        // Покадровый эталон имеет смысл только для покадрового плана.
        let verify_body = self.cfg.orchestrator.verify_body_frames
            && !self.replay.body_frames.is_empty()
            && ms_plan.is_empty();
        let setup = agent.play_setup(
            &self.replay.events,
            &self.replay.body_frames,
            verify_body,
            &ms_plan,
        )?;
        if setup.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(ReplayError::Msg(format!("playSetup failed: {setup}")));
        }

        // Guarantee play_stop() runs regardless of Ok / Err / Ctrl+C
        let res = if ms_plan.is_empty() {
            self.run_inner(agent, phantom, aborted, &anchor_kind, anchor_rec, &plan, verify_body)
        } else {
            self.run_ms(agent, phantom, aborted, &ms_plan)
        };
        if let Err(e) = agent.play_stop() {
            eprintln!("WARN orch: play_stop cleanup failed: {e}");
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn run_inner(
        &mut self,
        agent: &mut TasAgent<'_>,
        phantom: &mut PhantomBridge,
        aborted: &AtomicBool,
        anchor_kind: &str,
        anchor_rec: i64,
        plan: &[PlanStep],
        verify_body: bool,
    ) -> Result<PlayReport, ReplayError> {
        if let Err(e) = phantom.connect() {
            eprintln!("WARN orch: phantom pre-connect failed: {e}");
        } else {
            eprintln!("INFO orch: phantom pre-connected");
        }

        self.jc_baseline = match agent.pump_jump_count() {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("WARN orch: pump_jump_count baseline failed: {e}");
                None
            }
        };

        let o = &self.cfg.orchestrator;
        let wall_limit_s = effective_wall_timeout(o.wall_timeout_s, o.nominal_fps, plan);
        eprintln!(
            "INFO orch: playSetup: anchor={}@{} jumps={} lead={:.0}ms check={}ms retry={} overshoot_tol={} jc_baseline={:?} wall_limit_s={}",
            anchor_kind,
            anchor_rec,
            plan.len(),
            o.predict_lead_ms,
            o.post_tap_check_ms,
            o.retry_on_miss,
            OVERSHOOT_TOLERANCE,
            self.jc_baseline,
            wall_limit_s
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "none".into())
        );
        eprintln!("INFO orch: tap position: ({}, {})", self.tap_x, self.tap_y);

        // Первый прыжок «в нулевой кадр» обычным путём не достать: цель наступает
        // не позже кадра, в котором хост узнаёт якорь. Пару тапов делает сам TAS:
        // 1-й стартует уровень, 2-й прыгает в первом кадре героя.
        let bootstrap = needs_bootstrap(plan);
        if let Some(step) = &bootstrap {
            match agent.play_state() {
                Ok(st) if st.phase == "waiting_unfreeze" => {}
                Ok(st) => eprintln!(
                    "WARN orch: нулевой кадр: фаза {} вместо waiting_unfreeze — уровень уже стартовал, тапы уйдут как есть",
                    st.phase
                ),
                Err(e) => eprintln!("WARN orch: нулевой кадр: play_state: {e}"),
            }
            let frame_ms = measure_frame_ms(agent);
            let gap_ms = zero_frame_gap_ms(o, step.frame_delta, frame_ms.unwrap_or(f64::NAN));
            eprintln!(
                "INFO orch: нулевой кадр: idx={} delta={} кадр≈{} мс — стартовый тап TAS, прыжок через {gap_ms:.1} мс",
                step.idx,
                step.frame_delta,
                frame_ms
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "?".into())
            );
            let start = phantom.tap(self.tap_x, self.tap_y);
            if !start.ok {
                return Err(ReplayError::Msg(format!(
                    "нулевой кадр: стартовый тап не прошёл: {}",
                    start.error.unwrap_or_default()
                )));
            }
            thread::sleep(Duration::from_micros((gap_ms * 1000.0) as u64));
            let jump = phantom.tap(self.tap_x, self.tap_y);
            if !jump.ok {
                return Err(ReplayError::Msg(format!(
                    "нулевой кадр: тап-прыжок не прошёл: {}",
                    jump.error.unwrap_or_default()
                )));
            }
            eprintln!(
                "INFO orch: нулевой кадр: тапы {:.1} мс + {:.1} мс (старт/прыжок)",
                start.duration_ms, jump.duration_ms
            );
        }

        let initial_state = self.wait_playing(agent, aborted)?;
        let wall0 = Instant::now();
        let mut fire_log = Vec::with_capacity(plan.len());
        if let Some(step) = &bootstrap {
            let target = initial_state.anchor.unwrap_or(0) + step.frame_delta;
            let mut rec = self
                .try_covered_by_user_tap(agent, step, target)
                .unwrap_or(FireRecord {
                    frame_error: MISSED,
                    tap_ack_ms: 0.0,
                    tap_count: 2,
                    note: "zero_frame_bootstrap".into(),
                });
            if rec.note == "covered_by_user_tap" {
                rec.note = "zero_frame_bootstrap".into();
            }
            let err = if rec.frame_error == MISSED {
                "промах".to_string()
            } else {
                format!("{:+}", rec.frame_error)
            };
            eprintln!(
                "INFO orch: нулевой кадр: idx={} target={} err={} note={}",
                step.idx, target, err, rec.note
            );
            fire_log.push(rec);
        }

        for (i, step) in plan.iter().enumerate() {
            // Первый шаг уже сделан парой тапов.
            if bootstrap.is_some() && i == 0 {
                continue;
            }
            if aborted.load(Ordering::SeqCst) {
                return Err(ReplayError::Aborted);
            }
            if let Some(limit) = wall_limit_s {
                if wall0.elapsed().as_secs_f64() > limit {
                    return Err(ReplayError::Msg(format!(
                        "wall_timeout (fired={}/{}, limit={limit:.0}s)",
                        fire_log.len(),
                        plan.len()
                    )));
                }
            }
            let fr = self.fire_async(
                agent,
                phantom,
                aborted,
                step,
                if i == 0 { Some(&initial_state) } else { None },
            )?;
            fire_log.push(fr);
        }

        let verify_bf = if verify_body {
            agent.play_verify().unwrap_or_else(|e| {
                eprintln!("WARN orch: play_verify: {e}");
                Value::Null
            })
        } else {
            json!({})
        };

        let durations: Vec<f64> = if fire_log.is_empty() {
            vec![0.0]
        } else {
            fire_log.iter().map(|fr| fr.tap_ack_ms).collect()
        };
        let errors: Vec<i64> = fire_log
            .iter()
            .filter(|fr| fr.frame_error != MISSED)
            .map(|fr| fr.frame_error)
            .collect();
        let abs_errors: Vec<i64> = errors.iter().map(|e| e.abs()).collect();

        Ok(PlayReport {
            jumps_planned: plan.len(),
            jumps_fired: fire_log.iter().filter(|fr| fr.frame_error != MISSED).count(),
            jumps_missed: fire_log.iter().filter(|fr| fr.frame_error == MISSED).count(),
            covered_by_user_tap: fire_log
                .iter()
                .filter(|fr| fr.note == "covered_by_user_tap")
                .count(),
            retries: fire_log.iter().filter(|fr| fr.tap_count > 1).count(),
            wall_limit_s,
            frame_error_stats: FrameErrorStats {
                min: errors.iter().copied().min(),
                med: median_i64(&errors),
                max: errors.iter().copied().max(),
                abs_med: median_i64(&abs_errors),
                abs_max: abs_errors.iter().copied().max(),
            },
            tap_stats_ms: TapStatsMs {
                min: durations.iter().copied().fold(f64::INFINITY, f64::min),
                med: median_f64(&durations),
                max: durations.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            },
            verify_body_frames: verify_bf,
            elapsed_s: wall0.elapsed().as_secs_f64(),
            ms_stats: None,
        })
    }

    /// Прогон по стенным часам: шаг `+400ms` означает тап через 400 мс после
    /// старта уровня, без пересчёта в кадры.
    ///
    /// Это второй путь исполнения рядом с покадровым `run_inner`/`fire_async`:
    /// общего у них только сам тап (`phantom.tap`) и проверка «прыжок случился»
    /// через журнал `jumpFn`. Объединять их в один цикл не стоит — условия
    /// взведения принципиально разные (кадр против часов).
    ///
    /// Точность ограничена опросом `poll_interval_ms` и задержкой тапа, поэтому
    /// фактическое отклонение печатается и попадает в отчёт.
    fn run_ms(
        &mut self,
        agent: &mut TasAgent<'_>,
        phantom: &mut PhantomBridge,
        aborted: &AtomicBool,
        steps: &[i64],
    ) -> Result<PlayReport, ReplayError> {
        if let Err(e) = phantom.connect() {
            eprintln!("WARN orch: phantom pre-connect failed: {e}");
        }
        let o = &self.cfg.orchestrator;
        let wall0 = Instant::now();
        let initial = self.wait_playing(agent, aborted)?;
        let base_ms = initial.elapsed_ms.unwrap_or(0.0);
        eprintln!(
            "INFO orch: план в миллисекундах: шагов {} (якорь уже прошёл {base_ms:.1} мс, lead={:.0} мс)",
            steps.len(),
            o.predict_lead_ms
        );

        let t0 = Instant::now();
        let elapsed_ms = || base_ms + t0.elapsed().as_secs_f64() * 1000.0;

        let mut fired = 0usize;
        let mut missed = 0usize;
        let mut errors: Vec<f64> = Vec::new();
        let mut taps: Vec<f64> = Vec::new();
        let mut retries = 0usize;

        for (idx, offset) in steps.iter().enumerate() {
            if let Some(limit) = o.wall_timeout_s.filter(|v| v.is_finite() && *v > 0.0) {
                if wall0.elapsed().as_secs_f64() > limit {
                    return Err(ReplayError::Msg(format!(
                        "wall_timeout (ms-план, шагов пройдено {idx}/{})",
                        steps.len()
                    )));
                }
            }
            let target_ms = *offset as f64;
            let fire_at = target_ms - o.predict_lead_ms;
            loop {
                if aborted.load(Ordering::SeqCst) {
                    return Err(ReplayError::Aborted);
                }
                let remain = fire_at - elapsed_ms();
                if remain <= 0.0 {
                    break;
                }
                if remain > 5.0 {
                    thread::sleep(Duration::from_millis((remain - 2.0) as u64));
                } else if remain > 1.0 {
                    thread::sleep(Duration::from_micros(500));
                } else {
                    std::hint::spin_loop();
                }
            }

            let jc_before = agent.pump_jump_count()?;
            let mut landed = false;
            let max_attempts = if o.retry_on_miss { 2 } else { 1 };
            for attempt in 1..=max_attempts {
                let tr = phantom.tap(self.tap_x, self.tap_y);
                if !tr.ok {
                    return Err(ReplayError::Msg(format!(
                        "phantom tap failed: {}",
                        tr.error.unwrap_or_default()
                    )));
                }
                taps.push(tr.duration_ms);
                if attempt > 1 {
                    retries += 1;
                }
                let hit = elapsed_ms();
                let deadline = Instant::now() + Duration::from_millis(o.post_tap_check_ms.max(20));
                loop {
                    thread::sleep(Duration::from_millis(5));
                    if let Ok(jumps) = agent.pump_jump_log_since(jc_before) {
                        if !jumps.is_empty() {
                            landed = true;
                            break;
                        }
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                }
                if landed {
                    errors.push(hit - target_ms);
                    eprintln!(
                        "INFO orch: ms idx={idx} target={target_ms:.0}ms hit={hit:.1}ms err={:+.1}ms tap={:.2}ms attempt={attempt}",
                        hit - target_ms,
                        tr.duration_ms
                    );
                    break;
                }
                if attempt < max_attempts {
                    eprintln!(
                        "WARN orch: ms idx={idx} target={target_ms:.0}ms — прыжка нет, повтор"
                    );
                }
            }
            if landed {
                fired += 1;
            } else {
                missed += 1;
                eprintln!("WARN orch: ms idx={idx} target={target_ms:.0}ms — пропущено");
            }
        }

        let durations = if taps.is_empty() { vec![0.0] } else { taps.clone() };
        let (min, med, max) = (
            errors.iter().copied().fold(f64::INFINITY, f64::min),
            median_f64(&errors),
            errors.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        );
        Ok(PlayReport {
            jumps_planned: steps.len(),
            jumps_fired: fired,
            jumps_missed: missed,
            covered_by_user_tap: 0,
            retries,
            wall_limit_s: o.wall_timeout_s,
            frame_error_stats: FrameErrorStats {
                min: None,
                med: None,
                max: None,
                abs_med: None,
                abs_max: None,
            },
            tap_stats_ms: TapStatsMs {
                min: durations.iter().copied().fold(f64::INFINITY, f64::min),
                med: median_f64(&durations),
                max: durations.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            },
            verify_body_frames: json!({}),
            elapsed_s: wall0.elapsed().as_secs_f64(),
            ms_stats: Some(MsStats {
                min: if min.is_finite() { min } else { 0.0 },
                med,
                max: if max.is_finite() { max } else { 0.0 },
            }),
        })
    }

    fn wait_playing(
        &self,
        agent: &mut TasAgent<'_>,
        aborted: &AtomicBool,
    ) -> Result<PlayState, ReplayError> {
        let o = &self.cfg.orchestrator;
        let t0 = Instant::now();
        let wait_limit = o
            .wall_timeout_s
            .filter(|v| v.is_finite() && *v > 0.0);
        let poll_dur = Duration::from_millis(o.poll_interval_ms.max(1));

        loop {
            if aborted.load(Ordering::SeqCst) {
                return Err(ReplayError::Aborted);
            }
            let st = agent.play_state()?;
            match st.phase.as_str() {
                "playing" => return Ok(st),
                "idle" => return Err(ReplayError::Msg("play setup not initialised".into())),
                other => {
                    if let Some(lim) = wait_limit {
                        if t0.elapsed().as_secs_f64() > lim {
                            return Err(ReplayError::Msg(format!("wall_timeout (phase={other})")));
                        }
                    }
                    thread::sleep(poll_dur);
                }
            }
        }
    }

    fn snap_at_frame(agent: &mut TasAgent<'_>, frame: i64) -> Value {
        let Ok(tail) = agent.ring_tail(4) else {
            return json!({});
        };
        for r in tail {
            if r.get("frame").and_then(|v| v.as_i64()) == Some(frame) {
                let mut map = serde_json::Map::new();
                for k in ["a0", "b0", "g80", "g84", "px", "py", "vx", "vy"] {
                    if let Some(v) = r.get(k) {
                        map.insert(k.to_string(), v.clone());
                    }
                }
                return Value::Object(map);
            }
        }
        json!({})
    }

    fn try_covered_by_user_tap(
        &self,
        agent: &mut TasAgent<'_>,
        jump: &PlanStep,
        target_frame: i64,
    ) -> Option<FireRecord> {
        let baseline = self.jc_baseline?;
        let early = match agent.pump_jump_log_since(baseline) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("WARN orch: pump_jump_log_since(jc_baseline) failed: {e}");
                return None;
            }
        };
        for ej in early {
            if (ej.frame - target_frame).abs() <= 5 {
                eprintln!(
                    "INFO orch: fired idx={} fired@{} target={} err={:+} note=covered_by_user_tap (jc_baseline={})",
                    jump.idx,
                    ej.frame,
                    target_frame,
                    ej.frame - target_frame,
                    baseline
                );
                return Some(FireRecord {
                    frame_error: ej.frame - target_frame,
                    tap_ack_ms: 0.0,
                    tap_count: 0,
                    note: "covered_by_user_tap".into(),
                });
            }
        }
        None
    }

    fn fire_async(
        &self,
        agent: &mut TasAgent<'_>,
        phantom: &mut PhantomBridge,
        aborted: &AtomicBool,
        jump: &PlanStep,
        initial_state: Option<&PlayState>,
    ) -> Result<FireRecord, ReplayError> {
        let o = &self.cfg.orchestrator;
        let fps = o.nominal_fps.max(1.0);
        let trigger_at_ms = o.predict_lead_ms + o.predict_margin_ms;
        let poll_dur = Duration::from_millis(o.poll_interval_ms.max(1));
        let stall_dur = Duration::from_secs(2);

        if jump.idx == 0 {
            if let Some(st0) = initial_state {
                if let Some(anchor) = st0.anchor {
                    let target_est = anchor + jump.frame_delta;
                    if let Some(rec) = self.try_covered_by_user_tap(agent, jump, target_est) {
                        return Ok(rec);
                    }
                }
            }
        }

        let t_start = Instant::now();
        let mut last_cur: i64 = -1;
        let mut last_cur_t = t_start;
        let mut first_iter = true;
        let mut overshoot: i64 = 0;

        let (cur_before, target_frame) = loop {
            if aborted.load(Ordering::SeqCst) {
                return Err(ReplayError::Aborted);
            }
            let st = if first_iter {
                first_iter = false;
                if let Some(s) = initial_state {
                    s.clone()
                } else {
                    agent.play_state()?
                }
            } else {
                agent.play_state()?
            };

            if st.phase != "playing" {
                return Err(ReplayError::Msg(format!(
                    "fire idx={}: phase={}",
                    jump.idx, st.phase
                )));
            }
            let anchor = st
                .anchor
                .ok_or_else(|| ReplayError::Msg("missing anchor in playing state".into()))?;
            let target_frame = anchor + jump.frame_delta;
            let cur = st.frame.unwrap_or(0);

            let now = Instant::now();
            if cur != last_cur {
                last_cur = cur;
                last_cur_t = now;
            } else if now.duration_since(last_cur_t) > stall_dur {
                eprintln!(
                    "WARN orch: fire idx={} GAME STALLED cur={} target={}",
                    jump.idx, cur, target_frame
                );
                return Ok(FireRecord {
                    frame_error: MISSED,
                    tap_ack_ms: 0.0,
                    tap_count: 0,
                    note: "game_stalled".into(),
                });
            }

            let frames_to_go = target_frame - cur;
            if frames_to_go < 0 {
                overshoot = -frames_to_go;
                if overshoot <= OVERSHOOT_TOLERANCE {
                    if let Some(rec) = self.try_covered_by_user_tap(agent, jump, target_frame) {
                        return Ok(rec);
                    }
                    eprintln!(
                        "INFO orch: fire idx={} cur={} target={} overshoot={} <={} — tapping anyway",
                        jump.idx, cur, target_frame, overshoot, OVERSHOOT_TOLERANCE
                    );
                    break (cur, target_frame);
                }
                eprintln!(
                    "WARN orch: fire idx={} SKIP (cur={} target={} overshoot={} >{})",
                    jump.idx, cur, target_frame, overshoot, OVERSHOOT_TOLERANCE
                );
                return Ok(FireRecord {
                    frame_error: MISSED,
                    tap_ack_ms: 0.0,
                    tap_count: 0,
                    note: "skipped_past_target".into(),
                });
            }

            let ttm_ms = (frames_to_go as f64) * 1000.0 / fps;
            if ttm_ms <= trigger_at_ms {
                break (cur, target_frame);
            }

            thread::sleep(poll_dur);

            if t_start.elapsed().as_secs_f64() > o.fire_hard_deadline_s {
                eprintln!(
                    "WARN orch: fire idx={} SKIP deadline (cur={} target={})",
                    jump.idx, cur, target_frame
                );
                return Ok(FireRecord {
                    frame_error: MISSED,
                    tap_ack_ms: 0.0,
                    tap_count: 0,
                    note: "deadline_skipped".into(),
                });
            }
        };

        // Re-check user tap coverage for idx=0 right before tapping,
        // without using jc_baseline for our own tap's verification!
        if jump.idx == 0 {
            if let Some(rec) = self.try_covered_by_user_tap(agent, jump, target_frame) {
                return Ok(rec);
            }
        }

        let pre_state = agent
            .ring_tail(1)
            .ok()
            .and_then(|v| v.into_iter().last())
            .unwrap_or_else(|| json!({}));

        eprintln!(
            "INFO orch: fire idx={} cur={} target={} frames_to_go={} overshoot={} lead={:.0} tap=({},{}) pre_state(a0={} g80={})",
            jump.idx,
            cur_before,
            target_frame,
            target_frame - cur_before,
            overshoot,
            o.predict_lead_ms,
            self.tap_x,
            self.tap_y,
            pre_state.get("a0").map(|v| v.to_string()).unwrap_or_else(|| "None".into()),
            pre_state.get("g80").map(|v| v.to_string()).unwrap_or_else(|| "None".into()),
        );

        // Always take fresh jump count right before tapping so earlier stray jumps
        // cannot produce false-positive verification.
        let jc_before = agent.pump_jump_count()?;
        let mut total_taps: u32 = 0;
        let mut total_tap_ms: f64 = 0.0;
        let mut new_jumps = Vec::new();
        let max_attempts = if o.retry_on_miss { 2 } else { 1 };

        for attempt in 1..=max_attempts {
            if attempt > 1 {
                // Check again before sending retry tap in case attempt 1 arrived late
                new_jumps = agent.pump_jump_log_since(jc_before)?;
                if !new_jumps.is_empty() {
                    break;
                }
            }
            let tr = phantom.tap(self.tap_x, self.tap_y);
            if !tr.ok {
                return Err(ReplayError::Msg(format!(
                    "phantom tap failed: {}",
                    tr.error.unwrap_or_default()
                )));
            }
            total_taps += 1;
            total_tap_ms += tr.duration_ms;

            thread::sleep(Duration::from_millis(o.post_tap_check_ms));
            new_jumps = agent.pump_jump_log_since(jc_before)?;
            if !new_jumps.is_empty() {
                break;
            }
            if attempt < max_attempts {
                eprintln!(
                    "WARN orch: fired idx={} attempt={} no jumpFn, retry in {}ms",
                    jump.idx, attempt, o.retry_delay_ms
                );
                thread::sleep(Duration::from_millis(o.retry_delay_ms));
            }
        }

        if new_jumps.is_empty() {
            eprintln!(
                "WARN orch: fired idx={} MISSED target={} taps={} tap_ms={:.2}",
                jump.idx, target_frame, total_taps, total_tap_ms
            );
            return Ok(FireRecord {
                frame_error: MISSED,
                tap_ack_ms: total_tap_ms,
                tap_count: total_taps,
                note: "missed_no_jumpfn".into(),
            });
        }

        if new_jumps.len() > 1 {
            let frames: Vec<i64> = new_jumps.iter().map(|j| j.frame).collect();
            eprintln!(
                "WARN orch: fired idx={} MULTI-JUMP count={} frames={:?}",
                jump.idx,
                new_jumps.len(),
                frames
            );
        }

        let fired_frame = new_jumps
            .iter()
            .map(|j| j.frame)
            .min_by_key(|f| (*f - target_frame).abs())
            .unwrap();
        let frame_error = fired_frame - target_frame;
        let mut snap_after = Self::snap_at_frame(agent, fired_frame + 1);
        if snap_after.as_object().map(|m| m.is_empty()).unwrap_or(true) {
            snap_after = Self::snap_at_frame(agent, fired_frame);
        }

        eprintln!(
            "INFO orch: fired idx={} fired@{} target={} err={:+} tap={:.2}ms taps={} snap_after(a0={} g80={})",
            jump.idx,
            fired_frame,
            target_frame,
            frame_error,
            total_tap_ms,
            total_taps,
            snap_after.get("a0").map(|v| v.to_string()).unwrap_or_else(|| "None".into()),
            snap_after.get("g80").map(|v| v.to_string()).unwrap_or_else(|| "None".into()),
        );

        Ok(FireRecord {
            frame_error,
            tap_ack_ms: total_tap_ms,
            tap_count: total_taps,
            note: "async_no_gate".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orch_cfg() -> OrchestratorConfig {
        OrchestratorConfig {
            nominal_fps: 60.0,
            predict_lead_ms: 0.0,
            predict_margin_ms: 0.0,
            zero_frame_gap_ms: 0.0,
            poll_interval_ms: 3,
            post_tap_check_ms: 30,
            retry_on_miss: true,
            retry_delay_ms: 50,
            fire_hard_deadline_s: 15.0,
            wall_timeout_s: None,
            verify_body_frames: false,
        }
    }

    fn plan_of(deltas: &[i64]) -> Vec<PlanStep> {
        deltas
            .iter()
            .enumerate()
            .map(|(idx, delta)| PlanStep {
                idx,
                rec_frame: 100 + delta,
                frame_delta: *delta,
            })
            .collect()
    }

    #[test]
    fn first_jump_on_zero_frame_needs_bootstrap() {
        assert_eq!(needs_bootstrap(&plan_of(&[0, 5])).map(|s| s.frame_delta), Some(0));
        assert_eq!(needs_bootstrap(&plan_of(&[1, 5])).map(|s| s.frame_delta), Some(1));
        // Дальше первого шага не смотрим: остальные достаются обычным тапом.
        assert!(needs_bootstrap(&plan_of(&[2, 0])).is_none());
        assert!(needs_bootstrap(&[]).is_none());
    }

    #[test]
    fn bootstrap_gap_counts_frames_plus_the_start_frame() {
        let o = orch_cfg();
        assert!((zero_frame_gap_ms(&o, 0, 16.6667) - 16.6667).abs() < 0.01);
        assert!((zero_frame_gap_ms(&o, 1, 16.6667) - 33.3333).abs() < 0.02);
        // Измеренный период кадра важнее номинального FPS.
        assert!((zero_frame_gap_ms(&o, 0, 26.0) - 26.0).abs() < 0.01);
        // Явная настройка важнее всего.
        let mut o = orch_cfg();
        o.zero_frame_gap_ms = 10.0;
        assert_eq!(zero_frame_gap_ms(&o, 0, 26.0), 10.0);
        // Период не измерился — берём номинальный.
        let o = orch_cfg();
        assert!((zero_frame_gap_ms(&o, 0, f64::NAN) - 16.6667).abs() < 0.01);
    }


    #[test]
    fn adaptive_wall_timeout_scales_for_long_plans() {
        let plan = vec![PlanStep {
            idx: 0,
            rec_frame: 36000,
            frame_delta: 36000, // 600s @ 60fps
        }];
        let eff = effective_wall_timeout(Some(300.0), 60.0, &plan).unwrap();
        assert!((eff - 960.0).abs() < 1e-6);
        assert!(effective_wall_timeout(Some(0.0), 60.0, &plan).is_none());
        assert!(effective_wall_timeout(None, 60.0, &plan).is_none());
    }
}
