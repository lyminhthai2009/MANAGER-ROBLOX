use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::mixer;
use crate::state::{
    normalize_ram_mode, normalize_window_mode, AppSettings, AppState, PerfModeSnapshot,
};
use crate::storage;
use crate::sysstats;

const MANAGED_FFLAG_KEYS: &[&str] = &[
    "DFIntDebugFRMQualityLevelOverride",
    "DFFlagTextureQualityOverrideEnabled",
    "DFIntTextureQualityOverride",
    "FIntDebugForceMSAASamples",
    "FIntFRMMaxGrassDistance",
    "FIntFRMMinGrassDistance",
    "FIntGrassMovementReducedMotionFactor",
    "DFIntCSGLevelOfDetailSwitchingDistance",
    "DFIntCSGLevelOfDetailSwitchingDistanceL12",
    "DFIntCSGLevelOfDetailSwitchingDistanceL23",
    "DFIntCSGLevelOfDetailSwitchingDistanceL34",
    "FFlagDebugSkyGray",
    "DFFlagDisableDPIScale",
    "FFlagHandleAltEnterFullscreenManually",
    "FFlagDebugGraphicsPreferD3D11",
    "FFlagDebugGraphicsPreferVulkan",
    "FFlagDebugGraphicsPreferOpenGL",
    "DFFlagDebugPauseVoxelizer",
];

const FG_GRACE_SECS: u64 = 8;

pub fn capture_perf_snapshot(
    settings: &AppSettings,
    current_fflags: &Map<String, Value>,
) -> PerfModeSnapshot {
    let mut prior_fflags = HashMap::new();
    for &key in MANAGED_FFLAG_KEYS {
        prior_fflags.insert(key.to_string(), current_fflags.get(key).cloned());
    }
    PerfModeSnapshot {
        anti_overload_mode: settings.anti_overload_mode,
        efficiency_mode: settings.efficiency_mode,
        fps_unlimited: settings.fps_unlimited,
        fps_cap: settings.fps_cap,
        graphics_auto: settings.graphics_auto,
        graphics_level: settings.graphics_level,
        master_volume: settings.master_volume,
        default_window_mode: normalize_window_mode(&settings.default_window_mode).to_string(),
        eco_target_ram_mb: settings.eco_target_ram_mb,
        eco_ram_trim_sec: settings.eco_ram_trim_sec,
        auto_ram_trim: settings.auto_ram_trim,
        background_cpu_mode: settings.background_cpu_mode.clone(),
        cpu_affinity_reserve_cores: settings.cpu_affinity_reserve_cores,
        equal_tab_mode: settings.equal_tab_mode,
        best_performance_cpu: settings.best_performance_cpu,
        prior_fflags,
    }
}

pub fn restore_perf_snapshot(
    settings: &mut AppSettings,
    fflags: &mut Map<String, Value>,
    snapshot: Option<PerfModeSnapshot>,
) {
    if let Some(snap) = snapshot {
        settings.anti_overload_mode = snap.anti_overload_mode;
        settings.efficiency_mode = snap.efficiency_mode;
        settings.fps_unlimited = snap.fps_unlimited;
        settings.fps_cap = snap.fps_cap.clamp(5, 240);
        settings.graphics_auto = snap.graphics_auto;
        settings.graphics_level = snap.graphics_level.clamp(1, 21);
        settings.master_volume = snap.master_volume.min(100);
        settings.default_window_mode = normalize_window_mode(&snap.default_window_mode).to_string();
        settings.eco_target_ram_mb = snap.eco_target_ram_mb.clamp(40, 1024);
        settings.eco_ram_trim_sec = snap.eco_ram_trim_sec.clamp(3, 300);
        settings.auto_ram_trim = snap.auto_ram_trim;
        settings.background_cpu_mode = snap.background_cpu_mode;
        settings.cpu_affinity_reserve_cores = snap.cpu_affinity_reserve_cores;
        settings.equal_tab_mode = snap.equal_tab_mode;
        settings.best_performance_cpu = snap.best_performance_cpu;

        for &key in MANAGED_FFLAG_KEYS {
            match snap.prior_fflags.get(key).and_then(|v| v.as_ref()) {
                Some(prev_val) => {
                    fflags.insert(key.to_string(), prev_val.clone());
                }
                None => {
                    fflags.remove(key);
                }
            }
        }
    } else {
        settings.anti_overload_mode = false;
        settings.efficiency_mode = false;
        settings.fps_unlimited = false;
        settings.fps_cap = 60;
        settings.graphics_auto = true;
        settings.graphics_level = 3;
        settings.default_window_mode = "normal".to_string();
        settings.eco_target_ram_mb = 185;
        settings.eco_ram_trim_sec = 20;
        settings.background_cpu_mode = "below_normal".to_string();
        for &key in MANAGED_FFLAG_KEYS {
            fflags.remove(key);
        }
    }
    settings.headless_mode = false;
}

pub const RAM_LOCK_BOOT_GRACE_SEC: i64 = 35;
pub const RAM_LOCK_MAX_MB: u32 = 400;

/// Pure RAM ceiling precedence helper (ONLY applies `HARDWS_MAX_ENABLE` when
/// `ram_mode == "hard_lock"` — `"compression"` and `"off"` NEVER apply a hard cap
/// so 8GB SSD machines experience zero forced pagefile thrashing!):
/// 1. `ram_mode != "hard_lock"` -> `None`
/// 2. Headless Mode -> `ecoTargetRamMb` (40..=400 MB) on all tabs
/// 3. Hard RAM Lock -> 2-stage ceiling on ALL tabs including FG:
///    - First 35s boot/map-load window: locked at 400 MB max
///    - Steady in-game (>=35s): locked strictly at `ramLockMb` (200..=400 MB, or tighter per-account limit)
pub fn effective_ram_cap_mb(
    settings: &AppSettings,
    per_account_limit: Option<u32>,
    _is_fg: bool,
    uptime_sec: i64,
) -> Option<u32> {
    if normalize_ram_mode(&settings.ram_mode) != "hard_lock" {
        return None;
    }
    if settings.headless_mode {
        return Some(settings.eco_target_ram_mb.clamp(40, RAM_LOCK_MAX_MB));
    }
    let steady = settings.ram_lock_mb.clamp(200, RAM_LOCK_MAX_MB);
    if uptime_sec >= 0 && uptime_sec < RAM_LOCK_BOOT_GRACE_SEC {
        return Some(RAM_LOCK_MAX_MB);
    }
    match per_account_limit {
        Some(l) if l > 0 => Some(l.clamp(80, RAM_LOCK_MAX_MB).min(steady)),
        _ => Some(steady),
    }
}

pub fn apply_ram_caps_now(state: &Arc<AppState>) -> usize {
    let settings = state.settings.read().clone();
    let accounts = state.accounts.read().clone();
    let now_ts = chrono::Utc::now().timestamp();
    let instances: Vec<(String, u32, bool, i64)> = state
        .instances
        .read()
        .values()
        .map(|i| (i.account_id.clone(), i.pid, i.is_foreground, (now_ts - i.started_at).max(0)))
        .collect();

    let mut applied = 0usize;
    for (aid, pid, is_fg, uptime_sec) in instances {
        if state.is_loading_boost(&aid, now_ts) {
            if sysstats::clear_working_set_cap(pid) {
                applied += 1;
            }
            continue;
        }
        let per_acc = accounts
            .iter()
            .find(|a| a.id == aid)
            .and_then(|a| a.ram_limit_mb);
        if let Some(cap_mb) = effective_ram_cap_mb(&settings, per_acc, is_fg, uptime_sec) {
            let (ok, _) = sysstats::enforce_working_set_hard_lock(pid, cap_mb);
            if ok {
                applied += 1;
            }
        } else if sysstats::clear_working_set_cap(pid) {
            applied += 1;
        }
    }
    applied
}

pub async fn set_ram_mode(
    state: &Arc<AppState>,
    mode: &str,
    hard_lock_mb: Option<u32>,
) -> Result<AppSettings, String> {
    let norm = normalize_ram_mode(mode);
    let next_settings = {
        let mut s = state.settings.write();
        s.ram_mode = norm.to_string();
        s.ram_lock_enabled = norm == "hard_lock";
        if let Some(mb) = hard_lock_mb {
            s.ram_lock_mb = mb.clamp(200, 400);
        } else {
            s.ram_lock_mb = s.ram_lock_mb.clamp(200, 400);
        }
        storage::save_settings(&s)?;
        s.clone()
    };

    let affected = apply_ram_caps_now(state);
    if norm != "hard_lock" {
        let pids: Vec<u32> = state.instances.read().values().map(|i| i.pid).collect();
        for pid in pids {
            sysstats::reset_soft_trim_state(pid);
        }
        let mut changed = false;
        {
            let mut instances = state.instances.write();
            for inst in instances.values_mut() {
                if inst.boost_state == "ssd_guard" || inst.boost_state == "compressed" {
                    inst.boost_state = "normal".to_string();
                    changed = true;
                }
            }
        }
        if changed {
            state.emit_instance_metrics();
        }
    }
    state.push_log(
        "SYSTEM",
        "info",
        match norm {
            "compression" => format!(
                "RAM Mode -> SSD-Safe Memory Compression (released hard caps on {affected} instance(s))"
            ),
            "hard_lock" => format!(
                "RAM Mode -> Hard RAM Lock ({} MB, applied to {affected} instance(s))",
                next_settings.ram_lock_mb
            ),
            _ => format!("RAM Mode -> Off (natural Windows sizing on {affected} instance(s))"),
        },
        "",
    );
    Ok(next_settings)
}

pub async fn set_ram_lock(
    state: &Arc<AppState>,
    enabled: bool,
    target_mb: Option<u32>,
) -> Result<AppSettings, String> {
    set_ram_mode(
        state,
        if enabled { "hard_lock" } else { "compression" },
        target_mb,
    )
    .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceSchedule {
    pub os_priority: &'static str,
    pub display_label: &'static str,
    pub eco_qos: bool,
    pub affinity_mask: Option<usize>,
    pub cpu_cap_percent: u32,
}

/// Computes an equal per-tab Job CPU hard cap for visible tabs in Equal Multi-Tab Mode
/// so every visible tab gets the exact same fair CPU share (max ~80% total across all tabs,
/// min 12% per tab) without any single focused tab starving the others.
pub fn compute_equal_tab_cpu_cap(visible_count: usize, bg_cpu_cap_percent: u32) -> u32 {
    if bg_cpu_cap_percent == 0 || visible_count <= 1 {
        return 0;
    }
    let fair_share = (80u32 / visible_count as u32).clamp(12, 60);
    bg_cpu_cap_percent.clamp(10, 80).min(fair_share)
}

/// Pure scheduling decision per instance:
/// 1. `is_loading_boost` -> `high` (HIGH_PRIORITY_CLASS), EcoQoS OFF, full cores, uncapped (fastest server/script load).
/// 2. `best_performance_cpu && !headless_mode` -> never throttle to EcoQoS/Idle or cap CPU!
///    FG/grace gets `above_normal`, BG gets `above_normal` during first 90s then `normal`, full cores, uncapped.
/// 3. Play-Ready active tab (`(is_fg || in_fg_grace) && !hidden && !minimized && play_ready_mode`)
///    -> `normal`, EcoQoS OFF, full cores, uncapped (instant full FPS when opening a tab).
/// 4. Hidden/Minimized tabs -> full EcoQoS + E-Core/BG affinity + bgCpuCapPercent.
/// 5. Visible tabs with `equal_tab_mode` ON -> identical priority (`below_normal`), EcoQoS OFF,
///    shared P+E cores, equal fair-share Job CPU cap.
/// 6. Classic asymmetric mode -> Foreground `normal`/uncapped; BG EcoQoS/E-core.
#[allow(clippy::too_many_arguments)]
pub fn plan_instance_scheduling(
    settings: &AppSettings,
    is_fg: bool,
    hidden: bool,
    minimized: bool,
    uptime: i64,
    visible_count: usize,
    full_mask: usize,
    shared_mask: Option<usize>,
    bg_mask: Option<usize>,
    is_loading_boost: bool,
    in_fg_grace: bool,
) -> InstanceSchedule {
    if is_loading_boost {
        return InstanceSchedule {
            os_priority: "high",
            display_label: "loading",
            eco_qos: false,
            affinity_mask: Some(full_mask),
            cpu_cap_percent: 0,
        };
    }

    if settings.best_performance_cpu && !settings.headless_mode {
        if (is_fg || in_fg_grace) && !hidden && !minimized {
            return InstanceSchedule {
                os_priority: "above_normal",
                display_label: "playing",
                eco_qos: false,
                affinity_mask: Some(full_mask),
                cpu_cap_percent: 0,
            };
        }
        return InstanceSchedule {
            os_priority: if uptime < 90 { "above_normal" } else { "normal" },
            display_label: "high_perf",
            eco_qos: false,
            affinity_mask: Some(full_mask),
            cpu_cap_percent: 0,
        };
    }

    if (is_fg || in_fg_grace) && !hidden && !minimized && settings.play_ready_mode {
        return InstanceSchedule {
            os_priority: "normal",
            display_label: "playing",
            eco_qos: false,
            affinity_mask: Some(full_mask),
            cpu_cap_percent: 0,
        };
    }

    let bg_mode: &'static str = if settings.anti_overload_mode || settings.efficiency_mode {
        "efficiency"
    } else {
        match settings.background_cpu_mode.as_str() {
            "efficiency" => "efficiency",
            "idle" => "idle",
            "below_normal" => "below_normal",
            _ => "normal",
        }
    };
    let bg_eco = bg_mode == "efficiency";
    let cap_after_boot = |pct: u32| -> u32 {
        if uptime < RAM_LOCK_BOOT_GRACE_SEC || pct == 0 {
            0
        } else {
            pct.clamp(10, 80)
        }
    };

    // 3. Minimized or Hidden tabs always use power-saving EcoQoS / E-core throttling
    if hidden || minimized {
        let active_throttle =
            settings.adaptive_cpu || settings.anti_overload_mode || settings.efficiency_mode;
        return InstanceSchedule {
            os_priority: if active_throttle { bg_mode } else { "normal" },
            display_label: if active_throttle { bg_mode } else { "normal" },
            eco_qos: active_throttle && bg_eco,
            affinity_mask: if active_throttle { bg_mask } else { Some(full_mask) },
            cpu_cap_percent: cap_after_boot(settings.bg_cpu_cap_percent),
        };
    }

    // 4. Equal Multi-Tab Mode (uniform FPS across visible tabs)
    if settings.equal_tab_mode && !settings.headless_mode {
        if visible_count <= 1 {
            return InstanceSchedule {
                os_priority: "normal",
                display_label: "balanced",
                eco_qos: false,
                affinity_mask: Some(full_mask),
                cpu_cap_percent: 0,
            };
        }
        let equal_cap = compute_equal_tab_cpu_cap(visible_count, settings.bg_cpu_cap_percent);
        return InstanceSchedule {
            os_priority: "below_normal",
            display_label: "balanced",
            eco_qos: false,
            affinity_mask: Some(shared_mask.unwrap_or(full_mask)),
            cpu_cap_percent: cap_after_boot(equal_cap),
        };
    }

    // 5. Classic asymmetric Focus-Main / Eco-BG mode
    let active_throttle =
        settings.adaptive_cpu || settings.anti_overload_mode || settings.efficiency_mode;
    if !active_throttle {
        return InstanceSchedule {
            os_priority: "normal",
            display_label: "normal",
            eco_qos: false,
            affinity_mask: Some(full_mask),
            cpu_cap_percent: if is_fg { 0 } else { cap_after_boot(settings.bg_cpu_cap_percent) },
        };
    }
    if is_fg {
        InstanceSchedule {
            os_priority: "normal",
            display_label: "normal",
            eco_qos: false,
            affinity_mask: Some(full_mask),
            cpu_cap_percent: 0,
        }
    } else {
        InstanceSchedule {
            os_priority: bg_mode,
            display_label: bg_mode,
            eco_qos: bg_eco,
            affinity_mask: bg_mask,
            cpu_cap_percent: cap_after_boot(settings.bg_cpu_cap_percent),
        }
    }
}

/// Immediately unthrottles a PID in <5ms for zero-latency launch/server-hop or Play-Ready focus.
pub fn instant_boost_pid(state: &Arc<AppState>, account_id: &str, pid: u32, for_loading: bool) {
    let cores = sysstats::logical_cpu_count();
    let full_mask = sysstats::full_affinity_mask(cores);
    let best_perf = state.settings.read().best_performance_cpu;
    let target_prio = if for_loading {
        "high"
    } else if best_perf {
        "above_normal"
    } else {
        "normal"
    };
    let _ = sysstats::clear_working_set_cap(pid);
    sysstats::reset_soft_trim_state(pid);
    let _ = sysstats::set_process_efficiency_mode(pid, false);
    let _ = sysstats::set_process_priority(pid, target_prio);
    let _ = sysstats::set_process_affinity(pid, full_mask);
    let _ = sysstats::apply_process_cpu_cap(pid, 0);

    let mut changed = false;
    if let Some(inst) = state.instances.write().get_mut(account_id) {
        let label = if for_loading { "loading" } else { "playing" };
        if inst.cpu_priority != label || inst.boost_state != label || (!for_loading && !inst.is_foreground) {
            inst.cpu_priority = label.to_string();
            inst.boost_state = label.to_string();
            if !for_loading {
                inst.is_foreground = true;
            }
            changed = true;
        }
    }
    if changed {
        state.emit_instance_metrics();
    }
}

pub fn spawn_performance_governor(state: Arc<AppState>) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        let cores = sysstats::logical_cpu_count();
        let full_mask = sysstats::full_affinity_mask(cores);
        let mut last_active_ts: HashMap<u32, i64> = HashMap::new();
        let mut prev_minimized: HashMap<u32, bool> = HashMap::new();
        let mut last_fg_at: HashMap<u32, Instant> = HashMap::new();
        let mut last_schedule: HashMap<u32, InstanceSchedule> = HashMap::new();
        let mut reassert_ticks: u32 = 0;

        loop {
            interval.tick().await;
            reassert_ticks = reassert_ticks.wrapping_add(1);
            let force_reassert = reassert_ticks % 20 == 0;
            let instances_snapshot: Vec<(String, u32, bool, bool, i64)> = state
                .instances
                .read()
                .values()
                .map(|i| (i.account_id.clone(), i.pid, i.hidden, i.minimized, i.started_at))
                .collect();

            let live_pids: Vec<u32> = instances_snapshot.iter().map(|(_, p, _, _, _)| *p).collect();
            sysstats::prune_cpu_jobs(&live_pids);
            sysstats::prune_working_set_cache(&live_pids);
            sysstats::prune_fault_rate_cache(&live_pids);
            sysstats::prune_soft_trim_state(&live_pids);
            last_active_ts.retain(|p, _| live_pids.contains(p));
            prev_minimized.retain(|p, _| live_pids.contains(p));
            last_fg_at.retain(|p, _| live_pids.contains(p));
            last_schedule.retain(|p, _| live_pids.contains(p));

            if instances_snapshot.is_empty() {
                continue;
            }

            let settings = state.settings.read().clone();
            let fg_pid = if state.helper.is_ready() {
                state.helper.fgpid().await.unwrap_or(0)
            } else {
                0
            };

            let shared_mask =
                sysstats::compute_background_affinity_mask(cores, settings.cpu_affinity_reserve_cores);
            let bg_mask = if settings.prefer_e_cores_bg {
                sysstats::e_core_affinity_mask().or(shared_mask)
            } else {
                shared_mask
            };
            let visible_count = instances_snapshot
                .iter()
                .filter(|(_, _, hidden, minimized, _)| !*hidden && !*minimized)
                .count();

            let now = chrono::Utc::now().timestamp();
            let now_inst = Instant::now();
            let auto_min_sec = if settings.auto_minimize_bg_sec >= 30 {
                settings.auto_minimize_bg_sec.clamp(30, 300) as i64
            } else {
                0
            };

            let mut metrics_changed = false;
            let mut structural_changed = false;
            let is_hard_lock = normalize_ram_mode(&settings.ram_mode) == "hard_lock";

            for (aid, pid, hidden, minimized, started_at) in instances_snapshot {
                let is_fg = fg_pid != 0 && fg_pid == pid && !hidden && !minimized;
                let was_min = prev_minimized.insert(pid, minimized).unwrap_or(false);
                if is_fg {
                    last_fg_at.insert(pid, now_inst);
                    last_active_ts.insert(pid, now);
                } else if was_min && !minimized {
                    last_fg_at.insert(pid, now_inst);
                    last_active_ts.insert(pid, now);
                } else {
                    last_active_ts.entry(pid).or_insert(now);
                }
                if hidden || minimized {
                    last_fg_at.remove(&pid);
                }
                let in_fg_grace = !is_fg
                    && !hidden
                    && !minimized
                    && last_fg_at
                        .get(&pid)
                        .map(|t| now_inst.saturating_duration_since(*t).as_secs() < FG_GRACE_SECS)
                        .unwrap_or(false);

                let is_loading = settings.loading_boost_enabled && state.is_loading_boost(&aid, now);
                let uptime = (now - started_at).max(0);

                let sched = plan_instance_scheduling(
                    &settings,
                    is_fg,
                    hidden,
                    minimized,
                    uptime,
                    visible_count,
                    full_mask,
                    shared_mask,
                    bg_mask,
                    is_loading,
                    in_fg_grace,
                );

                // Avoid redundant Win32 syscalls every 500ms unless the effective schedule changed;
                // periodically re-assert HighQoS (every ~10s) when best_performance_cpu/loading is active
                // so Windows 11 cannot silently re-apply Efficiency Mode to minimized/occluded windows.
                let need_reassert = force_reassert && (settings.best_performance_cpu || is_loading);
                if last_schedule.get(&pid) != Some(&sched) || need_reassert {
                    let _ = sysstats::set_process_priority(pid, sched.os_priority);
                    let _ = sysstats::set_process_efficiency_mode(pid, sched.eco_qos);
                    if let Some(mask) = sched.affinity_mask {
                        let _ = sysstats::set_process_affinity(pid, mask);
                    }
                    if is_loading || settings.best_performance_cpu || (!is_hard_lock && (is_fg || in_fg_grace)) {
                        let _ = sysstats::clear_working_set_cap(pid);
                    }
                    if let Err(err) = sysstats::apply_process_cpu_cap(pid, sched.cpu_cap_percent) {
                        state.push_log("SYSTEM", "warn", err, format!("pid={pid}"));
                    }
                    last_schedule.insert(pid, sched.clone());
                }

                // Background GPU Saver: auto-minimize idle unfocused windows after autoMinimizeBgSec
                if auto_min_sec > 0
                    && !is_fg
                    && !in_fg_grace
                    && !is_loading
                    && !hidden
                    && !minimized
                    && uptime >= RAM_LOCK_BOOT_GRACE_SEC
                    && state.helper.is_ready()
                {
                    let idle = now - last_active_ts.get(&pid).copied().unwrap_or(now);
                    if idle >= auto_min_sec
                        && state
                            .helper
                            .window_action(pid, "min", None, None)
                            .await
                            .unwrap_or(false)
                    {
                        if let Some(inst) = state.instances.write().get_mut(&aid) {
                            inst.minimized = true;
                        }
                        prev_minimized.insert(pid, true);
                        last_fg_at.remove(&pid);
                        structural_changed = true;
                    }
                }

                if let Some(inst) = state.instances.write().get_mut(&aid) {
                    let next_boost = if is_loading {
                        "loading"
                    } else if (is_fg || in_fg_grace) && (settings.play_ready_mode || settings.best_performance_cpu) && !hidden && !minimized {
                        "playing"
                    } else if sched.display_label == "high_perf"
                        && inst.boost_state != "compressed"
                        && inst.boost_state != "ssd_guard"
                    {
                        "high_perf"
                    } else if inst.boost_state == "loading"
                        || inst.boost_state == "playing"
                        || (inst.boost_state == "high_perf" && sched.display_label != "high_perf")
                    {
                        "normal"
                    } else {
                        inst.boost_state.as_str()
                    }
                    .to_string();

                    if inst.is_foreground != is_fg
                        || inst.cpu_priority != sched.display_label
                        || inst.boost_state != next_boost
                    {
                        inst.is_foreground = is_fg;
                        inst.cpu_priority = sched.display_label.to_string();
                        inst.boost_state = next_boost;
                        metrics_changed = true;
                    }
                }
            }

            if structural_changed {
                state.emit_instances();
            } else if metrics_changed {
                state.emit_instance_metrics();
            }
        }
    });
}

pub async fn set_anti_overload_mode(
    state: &Arc<AppState>,
    enabled: bool,
) -> Result<AppSettings, String> {
    let custom_path = state.settings.read().custom_install_path.clone();
    let existing_fflags = mixer::read_fflags_map(&custom_path);
    let farm_fps;
    let target_ram_mb;
    let effective_fps;
    let restored_fflags;
    let next_settings = {
        let mut s = state.settings.write();
        farm_fps = s.farm_fps_cap.clamp(5, 120);
        target_ram_mb = s.eco_target_ram_mb.clamp(40, 1024);

        if enabled {
            if s.perf_mode_snapshot.is_none() {
                s.perf_mode_snapshot = Some(capture_perf_snapshot(&s, &existing_fflags));
            }
            effective_fps = if s.play_ready_mode {
                s.play_fps_cap.clamp(30, 240)
            } else {
                farm_fps
            };
            s.anti_overload_mode = true;
            s.best_performance_cpu = false;
            s.equal_tab_mode = false;
            s.graphics_auto = false;
            s.graphics_level = 1;
            s.fps_unlimited = false;
            s.fps_cap = effective_fps;
            s.fps_lock_guard = true;
            s.master_volume = 0;
            s.adaptive_cpu = true;
            s.efficiency_mode = true;
            s.auto_ram_trim = normalize_ram_mode(&s.ram_mode) == "hard_lock";
            s.background_cpu_mode = "efficiency".to_string();
            s.cpu_affinity_reserve_cores = true;
            restored_fflags = None;
        } else {
            effective_fps = s.fps_cap;
            let snap = s.perf_mode_snapshot.take();
            let mut fflags = existing_fflags.clone();
            restore_perf_snapshot(&mut s, &mut fflags, snap);
            s.anti_overload_mode = false;
            restored_fflags = Some(fflags);
        }
        storage::save_settings(&s)?;
        s.clone()
    };

    if enabled {
        // Apply 100%-allowlisted low-RAM/VRAM Roblox FastFlags + Graphics=1
        let mut flags = existing_fflags;
        for (k, v) in mixer::low_ram_8gb_fflags_preset() {
            flags.insert(k, v);
        }
        let _ = mixer::write_fflags_map(&custom_path, &flags);
        let _ = mixer::apply_graphics_xml(false, 1);
        let _ = mixer::apply_fps_xml_and_fflags(false, effective_fps, &custom_path);

        if state.helper.is_ready() {
            let _ = state.helper.set_volume(0).await;
        }

        // Engage Windows 11 Efficiency Mode (EcoQoS) on background tabs without SSD-damaging hard caps
        let cores = sysstats::logical_cpu_count();
        let bg_mask = sysstats::compute_background_affinity_mask(cores, true);
        let ram_mode = normalize_ram_mode(&next_settings.ram_mode);
        let (ram_pct, _, _, avail_phys_mb) = sysstats::sample_memory_detailed();
        let mc_active = sysstats::is_memory_compression_active();
        let ssd_safe = sysstats::is_ssd_safe_to_trim(ram_pct, avail_phys_mb, 0, mc_active);

        let running: Vec<(String, u32, bool)> = state
            .instances
            .read()
            .values()
            .map(|i| (i.account_id.clone(), i.pid, i.is_foreground))
            .collect();
        let mut trimmed = 0usize;
        for (aid, pid, is_fg) in running {
            if !is_fg {
                let _ = sysstats::set_process_priority(pid, "efficiency");
                let _ = sysstats::set_process_efficiency_mode(pid, true);
                if let Some(mask) = bg_mask {
                    let _ = sysstats::set_process_affinity(pid, mask);
                }
                if ram_mode == "hard_lock" {
                    if sysstats::trim_and_cap_working_set(pid, Some(target_ram_mb)) {
                        trimmed += 1;
                    }
                } else if ram_mode == "compression" && ssd_safe && sysstats::soft_trim_for_compression(pid) {
                    trimmed += 1;
                }
                if let Some(inst) = state.instances.write().get_mut(&aid) {
                    inst.cpu_priority = "efficiency".to_string();
                }
            }
        }
        state.emit_instance_metrics();
        state.push_log(
            "SYSTEM",
            "info",
            format!(
                "Efficiency & Anti-Overload ENABLED (FPS={effective_fps}, RAM={ram_mode}, EcoQoS=ON, trimmed={trimmed})"
            ),
            "",
        );
    } else {
        let cores = sysstats::logical_cpu_count();
        let full_mask = sysstats::full_affinity_mask(cores);
        let running: Vec<(String, u32, bool, bool)> = state
            .instances
            .read()
            .values()
            .map(|i| (i.account_id.clone(), i.pid, i.is_foreground, i.hidden))
            .collect();
        let mut unhidden_any = false;
        for (aid, pid, is_fg, was_hidden) in running {
            if was_hidden && !next_settings.headless_mode && state.helper.is_ready() {
                if state
                    .helper
                    .window_action(pid, "unhide", None, None)
                    .await
                    .unwrap_or(false)
                {
                    unhidden_any = true;
                }
            }
            let target_prio = if is_fg {
                "normal"
            } else {
                next_settings.background_cpu_mode.as_str()
            };
            let _ = sysstats::set_process_efficiency_mode(pid, false);
            let _ = sysstats::set_process_priority(pid, target_prio);
            let _ = sysstats::set_process_affinity(pid, full_mask);
            if !next_settings.ram_lock_enabled {
                let _ = sysstats::clear_working_set_cap(pid);
            }
            if let Some(inst) = state.instances.write().get_mut(&aid) {
                inst.cpu_priority = target_prio.to_string();
                if was_hidden && !next_settings.headless_mode {
                    inst.hidden = false;
                    inst.minimized = true;
                }
            }
        }
        if next_settings.ram_lock_enabled {
            let _ = apply_ram_caps_now(state);
        }
        if unhidden_any {
            state.emit_instances();
        } else {
            state.emit_instance_metrics();
        }
        if let Some(fflags) = restored_fflags {
            let _ = mixer::write_fflags_map(&custom_path, &fflags);
        }
        let _ = mixer::apply_graphics_xml(next_settings.graphics_auto, next_settings.graphics_level);
        let _ = mixer::apply_fps_xml_and_fflags(
            next_settings.fps_unlimited,
            next_settings.fps_cap,
            &custom_path,
        );
        if state.helper.is_ready() {
            let _ = state.helper.set_volume(next_settings.master_volume).await;
        }
        state.push_log(
            "SYSTEM",
            "info",
            format!(
                "Anti-Overload Mode disabled (restored FPS={}, Graphics={})",
                next_settings.fps_cap,
                if next_settings.graphics_auto {
                    "Auto".to_string()
                } else {
                    next_settings.graphics_level.to_string()
                }
            ),
            "",
        );
    }

    Ok(next_settings)
}

pub async fn set_headless_mode(
    state: &Arc<AppState>,
    enabled: bool,
) -> Result<AppSettings, String> {
    let custom_path = state.settings.read().custom_install_path.clone();
    let existing_fflags = mixer::read_fflags_map(&custom_path);
    let restored_fflags;
    let next_settings = {
        let mut s = state.settings.write();

        if enabled {
            if s.perf_mode_snapshot.is_none() {
                s.perf_mode_snapshot = Some(capture_perf_snapshot(&s, &existing_fflags));
            }
            s.headless_mode = true;
            s.best_performance_cpu = false;
            s.equal_tab_mode = false;
            s.anti_overload_mode = true;
            s.best_performance_cpu = false;
            s.equal_tab_mode = false;
            s.efficiency_mode = true;
            s.adaptive_cpu = true;
            s.background_cpu_mode = "efficiency".to_string();
            s.cpu_affinity_reserve_cores = true;
            s.auto_ram_trim = true;
            s.default_window_mode = "hide".to_string();
            s.eco_target_ram_mb = 80;
            s.eco_ram_trim_sec = 4;
            s.farm_fps_cap = 5;
            s.fps_unlimited = false;
            s.fps_cap = 5;
            s.fps_lock_guard = true;
            s.graphics_auto = false;
            s.graphics_level = 1;
            s.master_volume = 0;
            restored_fflags = None;
        } else {
            let snap = s.perf_mode_snapshot.take();
            let mut fflags = existing_fflags.clone();
            restore_perf_snapshot(&mut s, &mut fflags, snap);
            restored_fflags = Some(fflags);
        }
        storage::save_settings(&s)?;
        s.clone()
    };

    if enabled {
        let mut flags = existing_fflags;
        for (k, v) in mixer::low_ram_8gb_fflags_preset() {
            flags.insert(k, v);
        }
        let _ = mixer::write_fflags_map(&custom_path, &flags);
        let _ = mixer::apply_graphics_xml(false, 1);
        let _ = mixer::apply_fps_xml_and_fflags(false, 5, &custom_path);

        if state.helper.is_ready() {
            let _ = state.helper.set_volume(0).await;
        }

        let cores = sysstats::logical_cpu_count();
        let bg_mask = sysstats::compute_background_affinity_mask(cores, true);
        let ram_mode = normalize_ram_mode(&next_settings.ram_mode);
        let (ram_pct, _, _, avail_phys_mb) = sysstats::sample_memory_detailed();
        let mc_active = sysstats::is_memory_compression_active();
        let ssd_safe = sysstats::is_ssd_safe_to_trim(ram_pct, avail_phys_mb, 0, mc_active);

        let running: Vec<(String, u32)> = state
            .instances
            .read()
            .values()
            .map(|i| (i.account_id.clone(), i.pid))
            .collect();

        let mut hidden_count = 0usize;
        for (aid, pid) in running {
            if state.helper.is_ready() {
                if state
                    .helper
                    .window_action(pid, "hide", None, None)
                    .await
                    .unwrap_or(false)
                {
                    hidden_count += 1;
                }
            }
            let _ = sysstats::set_process_priority(pid, "efficiency");
            let _ = sysstats::set_process_efficiency_mode(pid, true);
            if let Some(mask) = bg_mask {
                let _ = sysstats::set_process_affinity(pid, mask);
            }
            if ram_mode == "hard_lock" {
                let _ = sysstats::trim_and_cap_working_set(pid, Some(80));
            } else if ram_mode == "compression" && ssd_safe {
                let _ = sysstats::soft_trim_for_compression(pid);
            }
            if let Some(inst) = state.instances.write().get_mut(&aid) {
                inst.hidden = true;
                inst.minimized = true;
                inst.is_foreground = false;
                inst.cpu_priority = "efficiency".to_string();
            }
        }
        state.emit_instances();
        state.push_log(
            "SYSTEM",
            "info",
            format!("Headless Mode ENABLED (FPS=5, RAM={ram_mode}, hidden={hidden_count})"),
            "",
        );
    } else {
        let cores = sysstats::logical_cpu_count();
        let full_mask = sysstats::full_affinity_mask(cores);
        let running: Vec<(String, u32, bool, bool)> = state
            .instances
            .read()
            .values()
            .map(|i| (i.account_id.clone(), i.pid, i.hidden, i.is_foreground))
            .collect();
        let mut unhidden = 0usize;
        for (aid, pid, was_hidden, is_fg) in running {
            if was_hidden && state.helper.is_ready() {
                if state
                    .helper
                    .window_action(pid, "unhide", None, None)
                    .await
                    .unwrap_or(false)
                {
                    unhidden += 1;
                }
            }
            let target_prio = if is_fg {
                "normal"
            } else {
                next_settings.background_cpu_mode.as_str()
            };
            let _ = sysstats::set_process_efficiency_mode(pid, next_settings.efficiency_mode && !is_fg);
            let _ = sysstats::set_process_priority(pid, target_prio);
            if is_fg || !next_settings.cpu_affinity_reserve_cores {
                let _ = sysstats::set_process_affinity(pid, full_mask);
            }
            if !next_settings.ram_lock_enabled {
                let _ = sysstats::clear_working_set_cap(pid);
            } else {
                let _ = sysstats::enforce_working_set_hard_lock(
                    pid,
                    next_settings.ram_lock_mb.clamp(200, 400),
                );
            }
            if let Some(inst) = state.instances.write().get_mut(&aid) {
                inst.hidden = false;
                inst.cpu_priority = target_prio.to_string();
            }
        }
        state.emit_instances();
        if let Some(fflags) = restored_fflags {
            let _ = mixer::write_fflags_map(&custom_path, &fflags);
        }
        let _ = mixer::apply_graphics_xml(next_settings.graphics_auto, next_settings.graphics_level);
        let _ = mixer::apply_fps_xml_and_fflags(
            next_settings.fps_unlimited,
            next_settings.fps_cap,
            &custom_path,
        );
        if state.helper.is_ready() {
            let _ = state.helper.set_volume(next_settings.master_volume).await;
        }
        state.push_log(
            "SYSTEM",
            "info",
            format!(
                "Headless Mode disabled (unhidden={unhidden}, restored FPS={}, Graphics={})",
                next_settings.fps_cap,
                if next_settings.graphics_auto {
                    "Auto".to_string()
                } else {
                    next_settings.graphics_level.to_string()
                }
            ),
            "",
        );
    }

    Ok(next_settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_effective_ram_cap_precedence_and_clamps() {
        let mut s = AppSettings::default();
        // Default SSD-Safe Memory Compression mode NEVER enforces hard WS ceiling
        assert_eq!(s.ram_mode, "compression");
        s.headless_mode = true;
        s.anti_overload_mode = true;
        s.efficiency_mode = true;
        assert_eq!(effective_ram_cap_mb(&s, Some(250), false, 60), None);

        // Off mode NEVER enforces hard WS ceiling
        s.ram_mode = "off".to_string();
        assert_eq!(effective_ram_cap_mb(&s, Some(250), false, 60), None);

        // Legacy opt-in Hard RAM Lock mode enforces 2-stage cap on both FG & BG
        s.ram_mode = "hard_lock".to_string();
        s.headless_mode = false;
        s.ram_lock_enabled = true;
        s.ram_lock_mb = 120; // below 200 -> clamped to 200 in steady state
        assert_eq!(effective_ram_cap_mb(&s, None, true, 10), Some(400));
        assert_eq!(effective_ram_cap_mb(&s, None, false, 34), Some(400));
        assert_eq!(effective_ram_cap_mb(&s, None, true, 35), Some(200));
        assert_eq!(effective_ram_cap_mb(&s, None, false, 60), Some(200));

        s.ram_lock_mb = 999; // above 400 -> clamped to 400
        assert_eq!(effective_ram_cap_mb(&s, None, true, 60), Some(400));
        assert_eq!(effective_ram_cap_mb(&s, Some(250), true, 60), Some(250));

        // Headless takes top precedence inside hard_lock mode
        s.headless_mode = true;
        s.eco_target_ram_mb = 80;
        assert_eq!(effective_ram_cap_mb(&s, Some(250), true, 10), Some(80));
        assert_eq!(effective_ram_cap_mb(&s, None, false, 60), Some(80));
    }

    #[test]
    fn perf_snapshot_restores_settings_and_removes_injected_fflags() {
        let mut s = AppSettings::default();
        s.fps_cap = 144;
        s.graphics_auto = false;
        s.graphics_level = 7;
        s.master_volume = 65;
        s.default_window_mode = "small".to_string();

        let mut flags = Map::new();
        flags.insert("UserCustomFlag".into(), Value::from(true));
        flags.insert("DFIntDebugFRMQualityLevelOverride".into(), Value::from(10));

        let snap = capture_perf_snapshot(&s, &flags);

        // Simulate Headless / Anti-Overload mutations
        s.headless_mode = true;
        s.anti_overload_mode = true;
        s.fps_cap = 5;
        s.graphics_level = 1;
        s.master_volume = 0;
        s.default_window_mode = "hide".to_string();
        flags.insert("FFlagDebugSkyGray".into(), Value::from(true));
        flags.insert("DFFlagDebugPauseVoxelizer".into(), Value::from(true));
        flags.insert("DFIntDebugFRMQualityLevelOverride".into(), Value::from(1));

        restore_perf_snapshot(&mut s, &mut flags, Some(snap));

        assert!(!s.headless_mode);
        assert!(!s.anti_overload_mode);
        assert_eq!(s.fps_cap, 144);
        assert_eq!(s.graphics_level, 7);
        assert_eq!(s.master_volume, 65);
        assert_eq!(s.default_window_mode, "small");
        assert_eq!(flags.get("UserCustomFlag"), Some(&Value::from(true)));
        assert_eq!(flags.get("DFIntDebugFRMQualityLevelOverride"), Some(&Value::from(10)));
        assert!(!flags.contains_key("FFlagDebugSkyGray"));
        assert!(!flags.contains_key("DFFlagDebugPauseVoxelizer"));
    }

    #[test]
    fn equal_tab_mode_schedules_all_visible_tabs_identically_without_e_core_starvation() {
        let mut s = AppSettings::default();
        s.best_performance_cpu = false;
        s.equal_tab_mode = true;
        s.play_ready_mode = false;
        s.efficiency_mode = true;
        s.prefer_e_cores_bg = true;
        s.bg_cpu_cap_percent = 50;

        let full_mask = 0xFFFFusize;
        let shared_mask = Some(0xFFFCusize); // 10 P-core threads + 4 E-cores (Core 0/1 reserved)
        let e_core_mask = Some(0xF000usize); // 4 E-cores only

        // 5 visible tabs with play_ready_mode off: FG and BG receive identical balanced share
        let fg = plan_instance_scheduling(&s, true, false, false, 60, 5, full_mask, shared_mask, e_core_mask, false, false);
        let bg = plan_instance_scheduling(&s, false, false, false, 60, 5, full_mask, shared_mask, e_core_mask, false, false);
        assert_eq!(fg, bg);
        assert_eq!(fg.os_priority, "below_normal");
        assert_eq!(fg.display_label, "balanced");
        assert!(!fg.eco_qos);
        assert_eq!(fg.affinity_mask, shared_mask);
        assert_eq!(fg.cpu_cap_percent, 16);

        // Loading / server-hop boost takes absolute top precedence even when minimized
        let loading = plan_instance_scheduling(&s, false, true, true, 60, 4, full_mask, shared_mask, e_core_mask, true, false);
        assert_eq!(loading.os_priority, "high");
        assert_eq!(loading.display_label, "loading");
        assert!(!loading.eco_qos);
        assert_eq!(loading.affinity_mask, Some(full_mask));
        assert_eq!(loading.cpu_cap_percent, 0);

        // Best Performance CPU mode keeps Roblox unthrottled (HighQoS, no EcoQoS, no CPU cap)
        s.best_performance_cpu = true;
        let bp_fg = plan_instance_scheduling(&s, true, false, false, 120, 4, full_mask, shared_mask, e_core_mask, false, false);
        assert_eq!(bp_fg.os_priority, "above_normal");
        assert_eq!(bp_fg.display_label, "playing");
        assert!(!bp_fg.eco_qos);
        assert_eq!(bp_fg.cpu_cap_percent, 0);
        let bp_bg_early = plan_instance_scheduling(&s, false, true, true, 40, 4, full_mask, shared_mask, e_core_mask, false, false);
        assert_eq!(bp_bg_early.os_priority, "above_normal");
        assert_eq!(bp_bg_early.display_label, "high_perf");
        assert!(!bp_bg_early.eco_qos);
        assert_eq!(bp_bg_early.cpu_cap_percent, 0);
        let bp_bg_steady = plan_instance_scheduling(&s, false, true, true, 120, 4, full_mask, shared_mask, e_core_mask, false, false);
        assert_eq!(bp_bg_steady.os_priority, "normal");
        assert_eq!(bp_bg_steady.display_label, "high_perf");
        assert!(!bp_bg_steady.eco_qos);
        assert_eq!(bp_bg_steady.affinity_mask, Some(full_mask));
        assert_eq!(bp_bg_steady.cpu_cap_percent, 0);
        s.best_performance_cpu = false;

        // Play-Ready focus gives full normal speed during foreground & 8s Alt-Tab grace
        s.play_ready_mode = true;
        let playing = plan_instance_scheduling(&s, true, false, false, 60, 4, full_mask, shared_mask, e_core_mask, false, false);
        let grace = plan_instance_scheduling(&s, false, false, false, 60, 4, full_mask, shared_mask, e_core_mask, false, true);
        assert_eq!(playing, grace);
        assert_eq!(playing.os_priority, "normal");
        assert_eq!(playing.display_label, "playing");
        assert!(!playing.eco_qos);
        assert_eq!(playing.cpu_cap_percent, 0);

        // Minimized tab STILL drops to EcoQoS + E-cores + bgCpuCapPercent
        let min_tab = plan_instance_scheduling(&s, false, false, true, 60, 4, full_mask, shared_mask, e_core_mask, false, false);
        assert_eq!(min_tab.os_priority, "efficiency");
        assert!(min_tab.eco_qos);
        assert_eq!(min_tab.affinity_mask, e_core_mask);
        assert_eq!(min_tab.cpu_cap_percent, 50);

        // Classic asymmetric mode when equal_tab_mode is OFF
        s.equal_tab_mode = false;
        s.play_ready_mode = false;
        let fg_classic = plan_instance_scheduling(&s, true, false, false, 60, 5, full_mask, shared_mask, e_core_mask, false, false);
        let bg_classic = plan_instance_scheduling(&s, false, false, false, 60, 5, full_mask, shared_mask, e_core_mask, false, false);
        assert_eq!(fg_classic.os_priority, "normal");
        assert!(!fg_classic.eco_qos);
        assert_eq!(fg_classic.cpu_cap_percent, 0);
        assert_eq!(bg_classic.os_priority, "efficiency");
        assert!(bg_classic.eco_qos);
        assert_eq!(bg_classic.affinity_mask, e_core_mask);
        assert_eq!(bg_classic.cpu_cap_percent, 50);

        // Equal cap helper edge cases
        assert_eq!(compute_equal_tab_cpu_cap(1, 50), 0);
        assert_eq!(compute_equal_tab_cpu_cap(5, 0), 0);
        assert_eq!(compute_equal_tab_cpu_cap(4, 50), 20);
        assert_eq!(compute_equal_tab_cpu_cap(5, 50), 16);
        assert_eq!(compute_equal_tab_cpu_cap(5, 15), 15);
        assert_eq!(compute_equal_tab_cpu_cap(8, 50), 12);
    }
}
