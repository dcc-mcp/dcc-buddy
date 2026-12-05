//! Pure cross-platform 60fps spring-physics, autonomous path/progress ramp,
//! LOD promotion, and 2D anti-collision layout state for parallel Swarm Cursors.
//! Completely decoupled from rendering and input execution.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use dcc_buddy_protocol::skin::{
    DEFAULT_CURSOR_TTL_MS, SwarmCursorEffect, SwarmCursorEvent, SwarmCursorImpression,
    SwarmCursorLod, SwarmCursorSpace, SwarmCursorStyle, SwarmCursorTool, SwarmDockMode,
    SwarmGoopCrown, SwarmGoopMood, SwarmOverlaySettings, SwarmSignalSlot, SwarmSkinSpec,
    parse_hex_rgb,
};

use super::sprites::SpriteCache;

const MAX_TRAIL_POINTS: usize = 14;
const MAX_PULSES: usize = 4;
const PULSE_DURATION_SECS: f32 = 0.52;
const HANDOFF_DURATION_SECS: f32 = 1.65;
const MERGE_DURATION_SECS: f32 = 0.55;
const FADE_OUT_SECS: f32 = 0.45;

#[derive(Debug, Clone, Copy)]
pub(crate) struct TrailSample {
    pub x: f32,
    pub y: f32,
    pub age_secs: f32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PulseWave {
    pub x: f32,
    pub y: f32,
    pub age_secs: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeaderDockSlot {
    pub slot_index: u8,
    pub resting: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveSwarmCursor {
    pub agent_id: String,
    pub name: String,
    pub role: Option<String>,
    pub rgb: (u8, u8, u8),
    pub tool: SwarmCursorTool,
    pub verb: Option<String>,
    pub detail: Option<String>,
    pub target_progress: Option<f32>,
    pub progress_start: f32,
    pub progress_ramp_elapsed: f32,
    pub progress_ramp_duration: f32,
    pub display_progress: f32,
    pub keys: Vec<String>,

    // Current spring-interpolated overlay-local coordinates
    pub x: f64,
    pub y: f64,
    pub vx: f64,
    pub vy: f64,
    pub target_x: f64,
    pub target_y: f64,

    // Autonomous multi-waypoint motion path in overlay-local pixels
    pub path_points: Vec<[f64; 2]>,
    pub path_elapsed: f32,
    pub path_duration: f32,

    // Optional overlay-local target highlight, zone claim, rubber-band & handoff arc
    pub highlight_rect: Option<[f32; 4]>,
    pub zone_rect: Option<[f32; 4]>,
    pub rubber_band_from: Option<[f32; 2]>,
    pub handoff_from: Option<[f32; 2]>,
    pub handoff_age_secs: f32,

    pub trail: VecDeque<TrailSample>,
    pub pulses: Vec<PulseWave>,
    pub last_event_at: Instant,
    pub detail_updated_at: Instant,
    pub ttl: Duration,
    pub opacity: f32,
    pub detail_opacity: f32,
    pub anim_phase: f32,
    /// Monotonic lifetime clock in seconds for smooth spritesheet atlas frame stepping.
    pub elapsed_secs: f32,

    // Companion physics, skin-driven SubD morphing, expression & DCC signal slot state
    pub mood: SwarmGoopMood,
    pub crown: SwarmGoopCrown,
    pub latch_anchor: Option<[f32; 2]>,
    pub look_at: Option<[f32; 2]>,
    pub goop_radius: f32,
    /// Target radius that `goop_radius` smoothly springs toward for dynamic multi-size hierarchies.
    pub target_radius: f32,
    pub parent_id: Option<String>,
    pub signal: Option<SwarmSignalSlot>,
    /// Live spring-interpolated Subdivision roundness ratio (`0.14` = SubD-0 sharp cube .. `0.74` = SubD-3 soft puff).
    pub subd_ratio: f32,
    pub look_dx: f32,
    pub look_dy: f32,
    pub blink_timer: f32,
    /// Seconds elapsed since entering `Happy` / `Done` celebration (drives Voxy's original hop + voxel confetti!).
    pub celebrate_age: f32,
    pub was_tethered: bool,
    pub snap_droplet: Option<[f32; 4]>, // [x, y, radius, age_secs]
    /// Dynamic DPI-aware top-header dock slot (`Some` when perched in titlebar/menubar strip).
    pub dock_slot: Option<HeaderDockSlot>,
    /// Live human-pointer proximity translucency multiplier (`0.18..=1.0`).
    pub hover_fade: f32,
    /// `Some(age_secs)` while a finished sub-agent is merging (shrinking + gliding) back into its parent.
    pub merge_age: Option<f32>,
    /// `Some(slot)` when a helper sub-agent has no own target and should orbit its parent's work point.
    pub follow_slot: Option<u8>,
    /// Sustained activity visual (`Scan` / `Seek` / `Assemble`) or `None`.
    pub activity: SwarmCursorEffect,
}

#[derive(Debug)]
pub(crate) struct SwarmSceneState {
    pub cursors: BTreeMap<String, ActiveSwarmCursor>,
    pub cursor_style: SwarmCursorStyle,
    pub skin: SwarmSkinSpec,
    pub sprite_cache: SpriteCache,
    pub lod_mode: SwarmCursorLod,
    pub dock_mode: SwarmDockMode,
    pub hud_title: Option<String>,
    pub metrics_text: Option<String>,
    pub cursor_scale: f32,
    pub font_scale: f32,
    pub adaptive_resolution: bool,
    pub reference_height: u32,
}

impl Default for SwarmSceneState {
    fn default() -> Self {
        Self {
            cursors: BTreeMap::new(),
            cursor_style: SwarmCursorStyle::default(),
            skin: SwarmSkinSpec::default(),
            sprite_cache: SpriteCache::default(),
            lod_mode: SwarmCursorLod::default(),
            dock_mode: SwarmDockMode::default(),
            hud_title: None,
            metrics_text: None,
            cursor_scale: 1.0,
            font_scale: 1.0,
            adaptive_resolution: true,
            reference_height: dcc_buddy_protocol::skin::DEFAULT_REFERENCE_HEIGHT,
        }
    }
}

/// Compute the target Subdivision corner-roundness ratio (`0.14` = crisp SubD-0 voxel .. `0.74` = plush SubD-3).
pub(crate) fn target_subd_ratio(
    signal: Option<&SwarmSignalSlot>,
    mood: SwarmGoopMood,
    subd_idle: f32,
    subd_work: f32,
) -> f32 {
    if let Some(sig) = signal {
        if let Some(lvl) = sig.subd_level {
            return match lvl {
                0 => 0.14,
                1 => 0.34,
                2 => 0.54,
                _ => 0.74,
            };
        }
        match sig.impression {
            SwarmCursorImpression::Smooth => return 0.76,
            SwarmCursorImpression::Bevel
            | SwarmCursorImpression::Extrude
            | SwarmCursorImpression::Boolean
            | SwarmCursorImpression::Click => return 0.28,
            SwarmCursorImpression::Sculpt | SwarmCursorImpression::Done => {
                return subd_idle.max(0.62);
            }
            SwarmCursorImpression::Type => return 0.24,
            _ => {}
        }
    }
    match mood {
        SwarmGoopMood::Work | SwarmGoopMood::Warn => subd_work,
        _ => subd_idle,
    }
}

/// Compute DPI-aware, caption-button-safe pixel coordinates (`[x, y]`, `latch_anchor`) for
/// header-docked companions so maximizing or resizing a DCC window never drifts Voxy over
/// Shelf/Outliner/Channel Box panels or under Windows `— □ ×` caption controls.
#[must_use]
pub(crate) fn compute_header_dock_px(
    width: i32,
    height: i32,
    dpi: u32,
    is_maximized: bool,
    slot_index: u8,
    resting: bool,
) -> ([f64; 2], [f32; 2]) {
    let dpi_scale = (f32::from(dpi.clamp(96, 384) as u16) / 96.0).clamp(1.0, 4.0);
    let w = (width.max(1)) as f32;
    let h = (height.max(1)) as f32;
    // Clear Windows minimize/maximize/close buttons (~142 DIP) + right-corner workspace switcher
    let right_safe_dip = if is_maximized { 216.0 } else { 172.0 };
    let slot_stride_dip = if is_maximized { 48.0 } else { 52.0 };
    let lead_x = (w - right_safe_dip * dpi_scale).max(w * 0.52);
    let min_x = (48.0 * dpi_scale).min(w * 0.45);
    let max_x = (w - 36.0 * dpi_scale).max(min_x);
    let x = (lead_x - f32::from(slot_index) * slot_stride_dip * dpi_scale).clamp(min_x, max_x);
    let base_y_dip = if is_maximized {
        if resting { 20.0 } else { 25.0 }
    } else if resting {
        22.0
    } else {
        28.0
    };
    let y = (base_y_dip * dpi_scale).min((h * 0.22).max(18.0));
    let latch_y = (3.0 * dpi_scale).min(y * 0.4);
    ([f64::from(x), f64::from(y)], [x, latch_y])
}

/// Keep only the sustained activity visuals; one-shot effects are handled as pulses/trails.
fn sustained_activity(effect: SwarmCursorEffect) -> SwarmCursorEffect {
    match effect {
        SwarmCursorEffect::Scan | SwarmCursorEffect::Seek | SwarmCursorEffect::Assemble => effect,
        _ => SwarmCursorEffect::None,
    }
}

/// Detect normalized top-header perch coordinates (`y <= 0.12 && x >= 0.60`) emitted by
/// `NativeOverlayRenderer` and map them to a discrete `HeaderDockSlot`.
fn infer_header_dock_slot(event: &SwarmCursorEvent) -> Option<HeaderDockSlot> {
    if event.space != SwarmCursorSpace::WindowNormalized
        || !event.path.is_empty()
        || event.highlight_rect.is_some()
        || !(0.60..=0.99).contains(&event.x)
        || !(0.0..=0.125).contains(&event.y)
    {
        return None;
    }
    let resting = event.mood == Some(SwarmGoopMood::Idle) && event.y <= 0.085;
    let slot_index = if resting || event.x >= 0.895 {
        0
    } else {
        (((0.90 - event.x) / 0.04).round().clamp(1.0, 12.0)) as u8
    };
    Some(HeaderDockSlot {
        slot_index,
        resting,
    })
}

/// Resolve an event point from `space` into overlay-local pixels.
pub(crate) fn resolve_point(
    space: SwarmCursorSpace,
    x: f64,
    y: f64,
    overlay_rect: [i32; 4],
) -> (f64, f64) {
    let [left, top, width, height] = overlay_rect;
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    match space {
        SwarmCursorSpace::WindowNormalized => (x * w, y * h),
        SwarmCursorSpace::WindowPx => (x, y),
        SwarmCursorSpace::ScreenPx => (x - f64::from(left), y - f64::from(top)),
    }
}

pub(crate) fn resolve_rect(
    space: SwarmCursorSpace,
    rect: [f64; 4],
    overlay_rect: [i32; 4],
) -> [f32; 4] {
    let [left, top, width, height] = overlay_rect;
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    match space {
        SwarmCursorSpace::WindowNormalized => [
            (rect[0] * w) as f32,
            (rect[1] * h) as f32,
            (rect[2] * w) as f32,
            (rect[3] * h) as f32,
        ],
        SwarmCursorSpace::WindowPx => [
            rect[0] as f32,
            rect[1] as f32,
            rect[2] as f32,
            rect[3] as f32,
        ],
        SwarmCursorSpace::ScreenPx => [
            (rect[0] - f64::from(left)) as f32,
            (rect[1] - f64::from(top)) as f32,
            rect[2] as f32,
            rect[3] as f32,
        ],
    }
}

impl SwarmSceneState {
    pub(crate) fn apply_settings(&mut self, settings: SwarmOverlaySettings) {
        let normalized = settings.normalized();
        if let Some(style) = normalized.cursor_style {
            self.cursor_style = style;
            // Sync built-in preset body shape when style changes without an explicit custom skin
            if normalized.skin.is_none() && normalized.skin_name.is_none() {
                match style {
                    SwarmCursorStyle::Voxy => self.skin = SwarmSkinSpec::voxy_default(),
                    SwarmCursorStyle::Hexie => self.skin = SwarmSkinSpec::hexie_preset(),
                    SwarmCursorStyle::Nody => self.skin = SwarmSkinSpec::nody_preset(),
                    SwarmCursorStyle::Goop => self.skin = SwarmSkinSpec::goop_preset(),
                    SwarmCursorStyle::Classic => {}
                }
            }
        }
        if let Some(skin_name) = normalized.skin_name.as_deref() {
            if let Some(preset) = SwarmSkinSpec::from_preset_name(skin_name) {
                self.skin = preset;
            } else if normalized.skin.is_none()
                && let Ok(loaded) = super::load_skin_spec_source(skin_name)
            {
                self.skin = loaded;
            }
        }
        if let Some(skin) = normalized.skin {
            self.skin = skin;
        }
        self.sprite_cache.sync_for_skin(&self.skin);
        if let Some(lod) = normalized.lod {
            self.lod_mode = lod;
        }
        if let Some(dock) = normalized.dock {
            self.dock_mode = dock;
        }
        if normalized.hud_title.is_some() {
            self.hud_title = normalized.hud_title;
        }
        if normalized.metrics_text.is_some() {
            self.metrics_text = normalized.metrics_text;
        }
        if let Some(cs) = normalized.cursor_scale {
            self.cursor_scale = cs;
        }
        if let Some(fs) = normalized.font_scale {
            self.font_scale = fs;
        }
        if let Some(ar) = normalized.adaptive_resolution {
            self.adaptive_resolution = ar;
        }
        if let Some(rh) = normalized.reference_height {
            self.reference_height = rh;
        }
    }

    /// Resolve effective visual LOD given current active cursor count.
    #[must_use]
    pub(crate) fn effective_lod(&self) -> SwarmCursorLod {
        match self.lod_mode {
            SwarmCursorLod::Auto => {
                let n = self.cursors.len();
                if n <= 4 {
                    SwarmCursorLod::Full
                } else if n <= 9 {
                    SwarmCursorLod::Compact
                } else {
                    SwarmCursorLod::Hive
                }
            }
            explicit => explicit,
        }
    }

    /// Return up to `max_focal` most recently updated active agent IDs.
    #[must_use]
    pub(crate) fn focal_agent_ids(&self, max_focal: usize) -> HashSet<String> {
        let mut ranked: Vec<(&String, Instant)> = self
            .cursors
            .iter()
            .map(|(id, c)| (id, c.detail_updated_at.max(c.last_event_at)))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        ranked
            .into_iter()
            .take(max_focal)
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(crate) fn apply_event(
        &mut self,
        event: SwarmCursorEvent,
        overlay_rect: [i32; 4],
        now: Instant,
    ) {
        if event.remove {
            let can_merge = !event.agent_id.starts_with("dispatch-travel-")
                && self
                    .cursors
                    .get(&event.agent_id)
                    .and_then(|c| c.parent_id.as_deref())
                    .is_some_and(|pid| self.cursors.contains_key(pid));
            if can_merge {
                if let Some(c) = self.cursors.get_mut(&event.agent_id)
                    && c.merge_age.is_none()
                {
                    c.merge_age = Some(0.0);
                    c.path_points.clear();
                    c.path_duration = 0.0;
                    c.verb = None;
                    c.detail = None;
                    c.target_progress = None;
                    c.highlight_rect = None;
                }
            } else {
                self.cursors.remove(&event.agent_id);
            }
            return;
        }
        let dock_slot = infer_header_dock_slot(&event);
        // `x = NaN` is a planner sentinel: `y >= 1` = follow parent in orbit slot `y`,
        // `y == 0` = hold the last work position (no jump back to the window header).
        let follow_slot =
            (event.x.is_nan() && event.y >= 1.0).then(|| event.y.clamp(1.0, 10.0) as u8);
        let hold_position = event.x.is_nan() && event.y < 1.0;
        let parent_pos = event
            .parent_id
            .as_deref()
            .and_then(|pid| self.cursors.get(pid))
            .map(|p| (p.x, p.y));
        let (mut tx, mut ty) = if follow_slot.is_some() {
            parent_pos.unwrap_or((
                f64::from(overlay_rect[2]) * 0.5,
                f64::from(overlay_rect[3]) * 0.5,
            ))
        } else if hold_position {
            self.cursors
                .get(&event.agent_id)
                .map(|c| (c.target_x, c.target_y))
                .or_else(|| {
                    event
                        .handoff_from
                        .map(|[hx, hy]| resolve_point(event.space, hx, hy, overlay_rect))
                })
                .unwrap_or_else(|| {
                    resolve_point(SwarmCursorSpace::WindowNormalized, 0.50, 0.30, overlay_rect)
                })
        } else {
            resolve_point(event.space, event.x, event.y, overlay_rect)
        };
        let role_hint = event
            .role
            .as_deref()
            .or_else(|| event.signal.as_ref().and_then(|s| s.modifier.as_deref()));
        let imp_override = self.skin.resolve_impression_override(event.signal.as_ref());
        let imp_color_rgb = imp_override
            .and_then(|ov| ov.color.as_deref())
            .and_then(parse_hex_rgb);
        let imp_radius_scale = imp_override.and_then(|ov| ov.radius_scale).unwrap_or(1.0);
        let rgb = if self.cursor_style.uses_sdf_companion() {
            if let Some(explicit_rgb) = event.color.as_deref().and_then(parse_hex_rgb) {
                explicit_rgb
            } else if let Some(override_rgb) = imp_color_rgb {
                override_rgb
            } else {
                self.skin
                    .resolve_agent_rgb(&event.agent_id, None, role_hint)
            }
        } else {
            event.resolved_rgb()
        };
        let name = event.resolved_name().to_owned();
        let ttl = Duration::from_millis(event.ttl_ms.unwrap_or(DEFAULT_CURSOR_TTL_MS));
        let highlight_rect = event
            .highlight_rect
            .map(|r| resolve_rect(event.space, r, overlay_rect));
        let zone_rect = event
            .zone_rect
            .map(|r| resolve_rect(event.space, r, overlay_rect));
        let rubber_band_from = event.rubber_band_from.map(|[rx, ry]| {
            let (px, py) = resolve_point(event.space, rx, ry, overlay_rect);
            [px as f32, py as f32]
        });
        let handoff_from = event.handoff_from.map(|[hx, hy]| {
            let (px, py) = resolve_point(event.space, hx, hy, overlay_rect);
            [px as f32, py as f32]
        });
        let mut latch_anchor = event.latch_anchor.map(|[lx, ry]| {
            let (px, py) = resolve_point(event.space, lx, ry, overlay_rect);
            [px as f32, py as f32]
        });
        if let Some(slot) = dock_slot {
            let ([dx, dy], dlatch) = compute_header_dock_px(
                overlay_rect[2],
                overlay_rect[3],
                96,
                overlay_rect[2] >= 1800 && overlay_rect[3] >= 1000,
                slot.slot_index,
                slot.resting,
            );
            tx = dx;
            ty = dy;
            latch_anchor = Some(dlatch);
        }
        let look_at = event.look_at.map(|[lx, ly]| {
            let (px, py) = resolve_point(event.space, lx, ly, overlay_rect);
            [px as f32, py as f32]
        });
        let path_points: Vec<[f64; 2]> = event
            .path
            .iter()
            .map(|&[px, py]| {
                let (rx, ry) = resolve_point(event.space, px, py, overlay_rect);
                [rx, ry]
            })
            .collect();
        let path_duration = event
            .path_duration_ms
            .map_or(0.0, |ms| (ms as f32) / 1000.0);
        let trigger_pulse = matches!(
            event.effect,
            SwarmCursorEffect::Pulse | SwarmCursorEffect::KeyCombo
        );
        let progress_ramp_duration = event
            .progress_duration_ms
            .map_or(0.0, |ms| (ms as f32) / 1000.0);

        if let Some(cursor) = self.cursors.get_mut(&event.agent_id) {
            cursor.merge_age = None;
            cursor.follow_slot = follow_slot;
            cursor.activity = sustained_activity(event.effect);
            cursor.name = name;
            if event.role.is_some() {
                cursor.role = event.role;
            }
            if event.color.is_some() || imp_color_rgb.is_some() {
                cursor.rgb = rgb;
            }
            let resetting_to_idle = event.mood == Some(SwarmGoopMood::Idle);
            cursor.tool = event.tool;
            if resetting_to_idle {
                cursor.verb = event.verb;
                cursor.detail = event.detail;
                cursor.detail_opacity = if cursor.detail.is_some() { 1.0 } else { 0.0 };
                cursor.target_progress = event.progress;
                if cursor.target_progress.is_none() {
                    cursor.display_progress = 0.0;
                    cursor.progress_ramp_duration = 0.0;
                }
            } else {
                if event.verb.is_some() {
                    cursor.verb = event.verb;
                }
                if event.detail.is_some() {
                    cursor.detail = event.detail;
                    cursor.detail_updated_at = now;
                    cursor.detail_opacity = 1.0;
                }
                if let Some(target_ramp) = event.progress_target {
                    let start_p = event.progress.unwrap_or(cursor.display_progress);
                    cursor.display_progress = start_p;
                    cursor.progress_start = start_p;
                    cursor.target_progress = Some(target_ramp);
                    cursor.progress_ramp_elapsed = 0.0;
                    cursor.progress_ramp_duration = progress_ramp_duration.max(0.15);
                } else if event.progress.is_some() {
                    cursor.target_progress = event.progress;
                    cursor.progress_ramp_duration = 0.0;
                }
            }
            cursor.keys = event.keys;
            if path_points.len() >= 2 && path_duration > 0.0 {
                cursor.path_points = path_points;
                cursor.path_elapsed = 0.0;
                cursor.path_duration = path_duration;
                cursor.target_x = cursor.path_points[0][0];
                cursor.target_y = cursor.path_points[0][1];
            } else {
                cursor.path_points.clear();
                cursor.path_duration = 0.0;
                cursor.target_x = tx;
                cursor.target_y = ty;
            }
            cursor.highlight_rect = highlight_rect;
            if zone_rect.is_some() {
                cursor.zone_rect = zone_rect;
            }
            cursor.rubber_band_from = rubber_band_from;
            if handoff_from.is_some() {
                cursor.handoff_from = handoff_from;
                cursor.handoff_age_secs = 0.0;
            }
            if let Some(mood) = event.mood {
                if mood == SwarmGoopMood::Happy && cursor.mood != SwarmGoopMood::Happy {
                    cursor.celebrate_age = 0.0;
                }
                cursor.mood = mood;
            }
            if let Some(crown) = event.crown {
                cursor.crown = crown;
            }
            cursor.dock_slot = dock_slot;
            cursor.latch_anchor = latch_anchor;
            if look_at.is_some() {
                cursor.look_at = look_at;
            }
            if let Some(radius) = event.radius {
                cursor.target_radius = (radius * imp_radius_scale).clamp(9.0, 56.0);
            } else if imp_override.and_then(|ov| ov.radius_scale).is_some() {
                let base = if cursor.parent_id.is_some() {
                    self.skin.swarm_split.sub_agent_radius
                } else {
                    self.skin.swarm_split.mother_radius
                };
                cursor.target_radius = (base * imp_radius_scale).clamp(9.0, 56.0);
            }
            if event.parent_id.is_some() {
                cursor.parent_id = event.parent_id;
            }
            if let Some(sig) = event.signal {
                if sig.impression == SwarmCursorImpression::Done && event.mood.is_none() {
                    if cursor.mood != SwarmGoopMood::Happy {
                        cursor.celebrate_age = 0.0;
                    }
                    cursor.mood = SwarmGoopMood::Happy;
                } else if sig.impression == SwarmCursorImpression::Warn && event.mood.is_none() {
                    cursor.mood = SwarmGoopMood::Warn;
                }
                cursor.signal = Some(sig);
            }
            cursor.last_event_at = now;
            cursor.ttl = ttl;
            cursor.opacity = 1.0;
            if trigger_pulse {
                if cursor.pulses.len() >= MAX_PULSES {
                    cursor.pulses.remove(0);
                }
                cursor.pulses.push(PulseWave {
                    x: cursor.target_x as f32,
                    y: cursor.target_y as f32,
                    age_secs: 0.0,
                });
            }
        } else {
            let mut pulses = Vec::new();
            // When splitting out of a Mother companion (`parent_id`), spawn at Mother's
            // live position so spring + pairwise `smin` physically peels the sub-agent off!
            let parent_origin = event
                .parent_id
                .as_deref()
                .and_then(|pid| self.cursors.get(pid))
                .map(|mother| (mother.x, mother.y));
            let (init_x, init_y, goal_x, goal_y) = if path_points.len() >= 2 && path_duration > 0.0
            {
                let (sx, sy) = parent_origin.unwrap_or((path_points[0][0], path_points[0][1]));
                (sx, sy, path_points[0][0], path_points[0][1])
            } else if let Some((px, py)) = parent_origin {
                (px, py, tx, ty)
            } else if let Some([hx, hy]) = handoff_from {
                let max_x = (overlay_rect[2].max(64) - 24) as f64;
                let max_y = (overlay_rect[3].max(64) - 24) as f64;
                (
                    f64::from(hx).clamp(24.0, max_x),
                    f64::from(hy).clamp(24.0, max_y),
                    tx,
                    ty,
                )
            } else {
                (tx, ty, tx, ty)
            };
            if trigger_pulse {
                pulses.push(PulseWave {
                    x: goal_x as f32,
                    y: goal_y as f32,
                    age_secs: 0.0,
                });
            }
            let init_progress = event.progress.unwrap_or(0.0);
            let target_progress = event.progress_target.or(event.progress);
            let ramp_dur = if event.progress_target.is_some() {
                progress_ramp_duration.max(0.15)
            } else {
                0.0
            };
            let default_radius = if event.parent_id.is_some() {
                self.skin.swarm_split.sub_agent_radius
            } else {
                self.skin.swarm_split.mother_radius
            };
            let init_mood =
                event
                    .mood
                    .unwrap_or_else(|| match event.signal.as_ref().map(|s| s.impression) {
                        Some(SwarmCursorImpression::Done) => SwarmGoopMood::Happy,
                        Some(SwarmCursorImpression::Warn) => SwarmGoopMood::Warn,
                        Some(SwarmCursorImpression::Idle) | None => SwarmGoopMood::Idle,
                        Some(_) => SwarmGoopMood::Work,
                    });
            let init_subd = target_subd_ratio(
                event.signal.as_ref(),
                init_mood,
                self.skin.geometry.subd_idle,
                self.skin.geometry.subd_work,
            );
            let base_radius =
                (event.radius.unwrap_or(default_radius) * imp_radius_scale).clamp(9.0, 56.0);
            // Split-out "budding": a child born from its parent starts as a tiny droplet
            // inside the parent body and springs up to full size while flying away.
            let spawn_radius = if parent_origin.is_some() || handoff_from.is_some() {
                base_radius * 0.32
            } else {
                base_radius
            };
            self.cursors.insert(
                event.agent_id.clone(),
                ActiveSwarmCursor {
                    agent_id: event.agent_id,
                    name,
                    role: event.role,
                    rgb,
                    tool: event.tool,
                    verb: event.verb,
                    detail: event.detail,
                    target_progress,
                    progress_start: init_progress,
                    progress_ramp_elapsed: 0.0,
                    progress_ramp_duration: ramp_dur,
                    display_progress: init_progress,
                    keys: event.keys,
                    x: init_x,
                    y: init_y,
                    vx: 0.0,
                    vy: 0.0,
                    target_x: goal_x,
                    target_y: goal_y,
                    path_points: if path_points.len() >= 2 && path_duration > 0.0 {
                        path_points
                    } else {
                        Vec::new()
                    },
                    path_elapsed: 0.0,
                    path_duration: if path_duration > 0.0 {
                        path_duration
                    } else {
                        0.0
                    },
                    highlight_rect,
                    zone_rect,
                    rubber_band_from,
                    handoff_from,
                    handoff_age_secs: 0.0,
                    trail: VecDeque::with_capacity(MAX_TRAIL_POINTS),
                    pulses,
                    last_event_at: now,
                    detail_updated_at: now,
                    ttl,
                    opacity: 1.0,
                    detail_opacity: 1.0,
                    anim_phase: 0.0,
                    elapsed_secs: 0.0,
                    mood: init_mood,
                    crown: event.crown.unwrap_or(SwarmGoopCrown::None),
                    latch_anchor,
                    look_at,
                    goop_radius: spawn_radius,
                    target_radius: base_radius,
                    parent_id: event.parent_id,
                    signal: event.signal,
                    subd_ratio: init_subd,
                    look_dx: 0.0,
                    look_dy: 0.15,
                    blink_timer: 0.0,
                    celebrate_age: 0.0,
                    was_tethered: latch_anchor.is_some(),
                    snap_droplet: None,
                    dock_slot,
                    hover_fade: 1.0,
                    merge_age: None,
                    follow_slot,
                    activity: sustained_activity(event.effect),
                },
            );
        }
    }

    pub(crate) fn clear(&mut self) {
        self.cursors.clear();
    }

    /// Advance autonomous paths, progress ramps, spring physics, trails, pulses, and TTL fade.
    #[allow(dead_code)]
    pub(crate) fn step(&mut self, dt_secs: f32, now: Instant) {
        self.step_interactive(dt_secs, now, None, 96, false, None);
    }

    /// Interactive step that also re-anchors header-docked companions on live window
    /// resize/maximize and ghost-fades/dodges companions when the human cursor approaches.
    pub(crate) fn step_interactive(
        &mut self,
        dt_secs: f32,
        now: Instant,
        overlay_rect: Option<[i32; 4]>,
        dpi: u32,
        is_maximized: bool,
        local_mouse: Option<[f32; 2]>,
    ) {
        let dt = f64::from(dt_secs.clamp(0.001, 0.05));
        let dpi_scale = (f32::from(dpi.clamp(96, 384) as u16) / 96.0).clamp(1.0, 4.0);
        let spring_omega = f64::from(self.skin.motion.spring_omega.clamp(8.0, 48.0));
        let blink_interval = self.skin.motion.blink_interval_secs;
        let mut expired = Vec::new();
        let positions: BTreeMap<String, (f64, f64, f32)> = self
            .cursors
            .iter()
            .map(|(id, c)| (id.clone(), (c.x, c.y, c.goop_radius)))
            .collect();

        for (id, cursor) in &mut self.cursors {
            cursor.anim_phase = (cursor.anim_phase + dt_secs * 3.0) % std::f32::consts::TAU;
            cursor.elapsed_secs += dt_secs;

            // Merge-back: glide into the parent body, shrink to a droplet, then dissolve.
            if let Some(age) = cursor.merge_age.as_mut() {
                *age += dt_secs;
                let parent = cursor
                    .parent_id
                    .as_deref()
                    .and_then(|pid| positions.get(pid));
                match parent {
                    Some(&(px, py, _)) if *age < MERGE_DURATION_SECS => {
                        cursor.target_x = px;
                        cursor.target_y = py;
                        cursor.dock_slot = None;
                        cursor.target_radius = (cursor.target_radius * 0.3).max(6.0);
                        cursor.last_event_at = now;
                    }
                    _ => {
                        expired.push(id.clone());
                        continue;
                    }
                }
            }

            // Helper sub-agents without their own target orbit the parent's live work point,
            // so the whole team gathers where the operation happens (never parked in the header).
            if cursor.merge_age.is_none()
                && let Some(slot) = cursor.follow_slot
                && let Some(&(px, py, pr)) = cursor
                    .parent_id
                    .as_deref()
                    .and_then(|pid| positions.get(pid))
            {
                const ORBIT_ANGLES_DEG: [f32; 6] = [140.0, 40.0, 195.0, -15.0, 100.0, 80.0];
                let base =
                    ORBIT_ANGLES_DEG[usize::from(slot.saturating_sub(1)) % ORBIT_ANGLES_DEG.len()];
                let wobble = (cursor.elapsed_secs * 0.9 + f32::from(slot)).sin() * 6.0;
                let ang = (base + wobble).to_radians();
                let dist = f64::from((pr * 2.7).max(34.0) + cursor.goop_radius);
                cursor.target_x = px + f64::from(ang.cos()) * dist;
                cursor.target_y = py + f64::from(ang.sin()) * dist;
                cursor.dock_slot = None;
                cursor.latch_anchor = None;
            }

            // Dynamically re-anchor header-docked companions whenever window bounds / maximize
            // state changes, and politely dodge aside if the human mouse approaches the header!
            if let (Some(slot), Some(bounds)) = (cursor.dock_slot, overlay_rect) {
                let ([mut dx, dy], mut dlatch) = compute_header_dock_px(
                    bounds[2],
                    bounds[3],
                    dpi,
                    is_maximized,
                    slot.slot_index,
                    slot.resting,
                );
                if let Some([mx, my]) = local_mouse {
                    let dist = (mx - dx as f32).hypot(my - dy as f32);
                    let dodge_r = 92.0 * dpi_scale;
                    if dist < dodge_r {
                        let strength = (1.0 - dist / dodge_r).clamp(0.0, 1.0);
                        let dir = if mx >= dx as f32 { -1.0 } else { 1.0 };
                        let shift = f64::from(dir * strength * 30.0 * dpi_scale);
                        let min_x = f64::from(44.0 * dpi_scale);
                        let max_x = f64::from((bounds[2] as f32 - 40.0 * dpi_scale).max(48.0));
                        dx = (dx + shift).clamp(min_x, max_x);
                        dlatch[0] = dx as f32;
                    }
                }
                cursor.target_x = dx;
                cursor.target_y = dy;
                cursor.latch_anchor = Some(dlatch);
            }

            // Advance autonomous multi-waypoint path if active
            if cursor.path_points.len() >= 2 && cursor.path_duration > 0.0 {
                cursor.path_elapsed = (cursor.path_elapsed + dt_secs).min(cursor.path_duration);
                let frac = (cursor.path_elapsed / cursor.path_duration).clamp(0.0, 1.0);
                // Smoothstep easing for organic human-like glide along path
                let eased = frac * frac * (3.0 - 2.0 * frac);
                let seg_f = eased * ((cursor.path_points.len() - 1) as f32);
                let idx = (seg_f.floor() as usize).min(cursor.path_points.len() - 2);
                let local_t = f64::from(seg_f - (idx as f32));
                let a = cursor.path_points[idx];
                let b = cursor.path_points[idx + 1];
                cursor.target_x = a[0] + (b[0] - a[0]) * local_t;
                cursor.target_y = a[1] + (b[1] - a[1]) * local_t;
                // Keep cursor alive while its autonomous path is actively running
                if cursor.path_elapsed < cursor.path_duration {
                    cursor.last_event_at = now;
                }
            }

            // Critically-damped spring integration (exact analytical step, configurable omega)
            let exp_factor = (-spring_omega * dt).exp();
            let dx = cursor.x - cursor.target_x;
            let dy = cursor.y - cursor.target_y;
            let new_dx = (dx + (cursor.vx + spring_omega * dx) * dt) * exp_factor;
            let new_dy = (dy + (cursor.vy + spring_omega * dy) * dt) * exp_factor;
            cursor.vx =
                (cursor.vx - spring_omega * (cursor.vx + spring_omega * dx) * dt) * exp_factor;
            cursor.vy =
                (cursor.vy - spring_omega * (cursor.vy + spring_omega * dy) * dt) * exp_factor;
            cursor.x = cursor.target_x + new_dx;
            cursor.y = cursor.target_y + new_dy;

            // Smooth autonomous progress ramp OR responsive exponential progress blend
            if let Some(target_p) = cursor.target_progress {
                if cursor.progress_ramp_duration > 0.0 {
                    cursor.progress_ramp_elapsed =
                        (cursor.progress_ramp_elapsed + dt_secs).min(cursor.progress_ramp_duration);
                    let u = (cursor.progress_ramp_elapsed / cursor.progress_ramp_duration)
                        .clamp(0.0, 1.0);
                    let eased = u * u * (3.0 - 2.0 * u);
                    cursor.display_progress =
                        cursor.progress_start + (target_p - cursor.progress_start) * eased;
                } else {
                    let blend = (dt_secs * 12.0).min(1.0);
                    cursor.display_progress += (target_p - cursor.display_progress) * blend;
                }
            }

            // Record motion trail sample when moving noticeably
            let speed_sq = cursor.vx * cursor.vx + cursor.vy * cursor.vy;
            if speed_sq > 600.0 {
                let should_push = cursor.trail.back().is_none_or(|last| {
                    let tx = cursor.x as f32 - last.x;
                    let ty = cursor.y as f32 - last.y;
                    tx * tx + ty * ty >= 30.0
                });
                if should_push {
                    if cursor.trail.len() >= MAX_TRAIL_POINTS {
                        cursor.trail.pop_front();
                    }
                    cursor.trail.push_back(TrailSample {
                        x: cursor.x as f32,
                        y: cursor.y as f32,
                        age_secs: 0.0,
                    });
                }
            }
            for sample in &mut cursor.trail {
                sample.age_secs += dt_secs;
            }
            while cursor.trail.front().is_some_and(|s| s.age_secs > 0.42) {
                cursor.trail.pop_front();
            }

            // Smoothly morph Voxy SubD corner ratio & dynamic radius toward active targets!
            let goal_subd = target_subd_ratio(
                cursor.signal.as_ref(),
                cursor.mood,
                self.skin.geometry.subd_idle,
                self.skin.geometry.subd_work,
            );
            let subd_blend = (dt_secs * 10.0).min(1.0);
            cursor.subd_ratio += (goal_subd - cursor.subd_ratio) * subd_blend;
            cursor.goop_radius += (cursor.target_radius - cursor.goop_radius) * subd_blend;
            if cursor.mood == SwarmGoopMood::Happy {
                cursor.celebrate_age = (cursor.celebrate_age + dt_secs).min(12.0);
            } else {
                cursor.celebrate_age = 0.0;
            }

            // Advance organic companion eye gaze, natural blink, and edge-peel snap droplet
            if blink_interval > 0.25 {
                cursor.blink_timer = (cursor.blink_timer + dt_secs) % blink_interval;
            } else {
                cursor.blink_timer = 0.0;
            }
            let (goal_lx, goal_ly) = if cursor.tool == SwarmCursorTool::Type {
                // Rhythmic slight down-forward gaze while typing into an input field
                let sway = (cursor.anim_phase * 2.4).sin() * 0.26;
                if let Some([lx, ly]) = cursor.look_at {
                    let ddx = lx - cursor.x as f32;
                    let ddy = ly - cursor.y as f32;
                    let len = ddx.hypot(ddy);
                    if len > 12.0 {
                        (ddx / len, (ddy / len).max(0.18))
                    } else {
                        (sway, 0.42)
                    }
                } else {
                    (sway, 0.42)
                }
            } else if let Some([lx, ly]) = cursor.look_at
                && (lx - cursor.x as f32).hypot(ly - cursor.y as f32) > 12.0
            {
                let ddx = lx - cursor.x as f32;
                let ddy = ly - cursor.y as f32;
                let len = ddx.hypot(ddy).max(1.0);
                (ddx / len, ddy / len)
            } else {
                let spd = (cursor.vx as f32).hypot(cursor.vy as f32);
                if spd > 18.0 {
                    ((cursor.vx as f32) / spd, (cursor.vy as f32) / spd)
                } else if let Some([mx, my]) = local_mouse {
                    // Naturally track the live cursor when resting or observing in place!
                    let ddx = mx - cursor.x as f32;
                    let ddy = my - cursor.y as f32;
                    let len = ddx.hypot(ddy);
                    if len > 4.0 {
                        let reach = (len / (160.0 * dpi_scale)).clamp(0.18, 1.0);
                        ((ddx / len) * reach, (ddy / len) * reach)
                    } else {
                        (0.0, 0.08)
                    }
                } else {
                    ((cursor.anim_phase * 0.45).sin() * 0.24, 0.12)
                }
            };
            let gaze_blend = (dt_secs * 14.0).min(1.0);
            cursor.look_dx += (goal_lx - cursor.look_dx) * gaze_blend;
            cursor.look_dy += (goal_ly - cursor.look_dy) * gaze_blend;

            if let Some([ax, ay]) = cursor.latch_anchor {
                let dist = (cursor.x as f32 - ax).hypot(cursor.y as f32 - ay);
                let snap_threshold = cursor.goop_radius * 4.6;
                let is_tethered = dist < snap_threshold;
                if cursor.was_tethered && !is_tethered {
                    // Just snapped free from window edge: spawn a tiny trailing goo droplet!
                    let mx = ax + (cursor.x as f32 - ax) * 0.58;
                    let my = ay + (cursor.y as f32 - ay) * 0.58;
                    cursor.snap_droplet = Some([mx, my, cursor.goop_radius * 0.24, 0.0]);
                }
                cursor.was_tethered = is_tethered;
            }
            if let Some(ref mut drop) = cursor.snap_droplet {
                drop[3] += dt_secs;
                // Gentle drift toward the Goop while shrinking away
                drop[0] += (cursor.x as f32 - drop[0]) * (dt_secs * 4.0).min(1.0);
                drop[1] += (cursor.y as f32 - drop[1]) * (dt_secs * 4.0).min(1.0);
                if drop[3] >= 0.55 {
                    cursor.snap_droplet = None;
                }
            }

            // Advance click pulse ripples
            for pulse in &mut cursor.pulses {
                pulse.age_secs += dt_secs;
            }
            cursor.pulses.retain(|p| p.age_secs < PULSE_DURATION_SECS);

            // Advance handoff arc fade
            if cursor.handoff_from.is_some() {
                cursor.handoff_age_secs += dt_secs;
                if cursor.handoff_age_secs >= HANDOFF_DURATION_SECS {
                    cursor.handoff_from = None;
                }
            }

            // Auto-fade detail comment gently after 2.6s
            let detail_age = now
                .saturating_duration_since(cursor.detail_updated_at)
                .as_secs_f32();
            cursor.detail_opacity = if detail_age <= 2.6 {
                1.0
            } else {
                (1.0 - (detail_age - 2.6) / 0.6).clamp(0.0, 1.0)
            };

            // Human pointer proximity ghost-fade: gently turn translucent glass (18% alpha)
            // when the user hovers over a header-docked or idle companion (Mode B/C yield).
            // Actively operating agents stay crisp and readable even when CUA places the OS
            // cursor on the exact element they are clicking or dragging!
            let allow_hover_ghost =
                cursor.dock_slot.is_some() || cursor.mood == SwarmGoopMood::Idle;
            let goal_hover_fade = if allow_hover_ghost && let Some([mx, my]) = local_mouse {
                let cx = cursor.x as f32;
                let cy = cursor.y as f32;
                let body_dist = (mx - cx).hypot(my - cy);
                let pill_dx = (mx - cx).abs() - 64.0 * dpi_scale;
                let pill_dy = (my - (cy + 34.0 * dpi_scale)).abs() - 20.0 * dpi_scale;
                let pill_dist = if cursor.mood != SwarmGoopMood::Idle {
                    pill_dx.max(0.0).hypot(pill_dy.max(0.0))
                } else {
                    f32::INFINITY
                };
                let near = body_dist.min(pill_dist);
                let inner_r = 36.0 * dpi_scale;
                let outer_r = 108.0 * dpi_scale;
                if near <= inner_r {
                    0.18
                } else if near < outer_r {
                    let t = (near - inner_r) / (outer_r - inner_r);
                    0.18 + 0.82 * (t * t * (3.0 - 2.0 * t))
                } else {
                    1.0
                }
            } else {
                1.0
            };
            let fade_speed = if goal_hover_fade < cursor.hover_fade {
                18.0
            } else {
                8.0
            };
            cursor.hover_fade +=
                (goal_hover_fade - cursor.hover_fade) * (dt_secs * fade_speed).min(1.0);

            // Cursor TTL fade-out combined with live pointer hover-fade
            let idle = now.saturating_duration_since(cursor.last_event_at);
            let ttl_opacity = if idle > cursor.ttl {
                let past = idle.saturating_sub(cursor.ttl).as_secs_f32();
                let op = (1.0 - past / FADE_OUT_SECS).clamp(0.0, 1.0);
                if op <= 0.001 {
                    expired.push(id.clone());
                }
                op
            } else {
                1.0
            };
            cursor.opacity = (ttl_opacity * cursor.hover_fade).clamp(0.0, 1.0);
            if let Some(age) = cursor.merge_age {
                let t = (age / MERGE_DURATION_SECS).clamp(0.0, 1.0);
                cursor.opacity *= 1.0 - t * t;
            }
        }

        for id in expired {
            self.cursors.remove(&id);
        }
    }
}

/// Resolve overlapping pill bounding boxes via fast O(N^2) 2D repulsion (4 iterations, < 5us for N<=32).
pub(crate) fn resolve_pill_repulsion(
    rects: &mut [[i32; 4]],
    canvas_w: i32,
    canvas_h: i32,
    pad: i32,
    reserved_right: i32,
) {
    let n = rects.len();
    if n <= 1 {
        return;
    }
    let min_x = 10;
    let max_right = (canvas_w - reserved_right - 10).max(200);
    let min_y = 54;
    let max_bottom = (canvas_h - 16).max(160);

    for _ in 0..4 {
        let mut any_overlap = false;
        for i in 0..n {
            for j in (i + 1)..n {
                let a = rects[i];
                let b = rects[j];
                let ox = (a[0] + a[2] + pad).min(b[0] + b[2] + pad) - a[0].max(b[0]);
                let oy = (a[1] + a[3] + pad).min(b[1] + b[3] + pad) - a[1].max(b[1]);
                if ox > 0 && oy > 0 {
                    any_overlap = true;
                    // Prefer vertical separation to preserve left-to-right 3D alignment
                    if oy <= ox + 28 {
                        let push = (oy + 1) / 2;
                        if a[1] <= b[1] {
                            rects[i][1] -= push;
                            rects[j][1] += push;
                        } else {
                            rects[i][1] += push;
                            rects[j][1] -= push;
                        }
                    } else {
                        let push = (ox + 1) / 2;
                        if a[0] <= b[0] {
                            rects[i][0] -= push;
                            rects[j][0] += push;
                        } else {
                            rects[i][0] += push;
                            rects[j][0] -= push;
                        }
                    }
                }
            }
        }
        for r in rects.iter_mut() {
            r[0] = r[0].clamp(min_x, (max_right - r[2]).max(min_x));
            r[1] = r[1].clamp(min_y, (max_bottom - r[3]).max(min_y));
        }
        if !any_overlap {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_event(id: &str, x: f64, y: f64) -> SwarmCursorEvent {
        SwarmCursorEvent {
            agent_id: id.into(),
            name: Some(id.into()),
            avatar: None,
            color: Some("#7C5CFF".into()),
            window_handle: None,
            space: SwarmCursorSpace::WindowNormalized,
            x,
            y,
            highlight_rect: None,
            zone_rect: None,
            rubber_band_from: None,
            handoff_from: None,
            role: Some("Sculpt".into()),
            tool: SwarmCursorTool::Brush,
            verb: Some("Smooth".into()),
            detail: Some("Moved to target".into()),
            progress: Some(0.5),
            progress_target: None,
            progress_duration_ms: None,
            path: vec![],
            path_duration_ms: None,
            effect: SwarmCursorEffect::Pulse,
            mood: None,
            crown: None,
            latch_anchor: None,
            look_at: None,
            radius: None,
            parent_id: None,
            signal: None,
            keys: vec![],
            ttl_ms: Some(3000),
            remove: false,
        }
    }

    #[test]
    fn sub_agent_splits_from_mother_and_morphs_subd_level() {
        let mut scene = SwarmSceneState::default();
        let rect = [0, 0, 1000, 1000];
        let t0 = Instant::now();
        let mother = base_event("mother_voxy", 0.5, 0.2);
        scene.apply_event(mother, rect, t0);

        let mut child = base_event("voxy_smooth", 0.8, 0.6);
        child.parent_id = Some("mother_voxy".into());
        child.signal = Some(SwarmSignalSlot {
            subd_level: Some(0),
            modifier: Some("bevel".into()),
            wireframe: Some(true),
            ..Default::default()
        });
        scene.apply_event(child, rect, t0 + Duration::from_millis(16));
        let c = scene.cursors.get("voxy_smooth").expect("child spawned");
        // Spawned right at Mother Voxy's coordinates for smooth `smin` split!
        assert!((c.x - 500.0).abs() < 1.0 && (c.y - 200.0).abs() < 1.0);
        assert!((c.target_x - 800.0).abs() < 1.0 && (c.target_y - 600.0).abs() < 1.0);
        assert!(
            c.subd_ratio < 0.20,
            "SubD-0 should start crisp, got {}",
            c.subd_ratio
        );

        // Now send Smooth SubD-3 signal and verify corner ratio smoothly rounds up!
        let mut smooth_upd = base_event("voxy_smooth", 0.8, 0.6);
        smooth_upd.signal = Some(SwarmSignalSlot {
            subd_level: Some(3),
            impression: SwarmCursorImpression::Smooth,
            ..Default::default()
        });
        scene.apply_event(smooth_upd, rect, t0 + Duration::from_millis(32));
        for step in 0..30 {
            scene.step(0.016, t0 + Duration::from_millis(48 + step * 16));
        }
        let c_after = scene.cursors.get("voxy_smooth").expect("child alive");
        assert!(
            c_after.subd_ratio > 0.68,
            "SubD-3 should smooth out, got {}",
            c_after.subd_ratio
        );
    }

    #[test]
    fn spring_converges_smoothly_without_overshoot() {
        let mut scene = SwarmSceneState::default();
        let rect = [0, 0, 1000, 1000];
        let t0 = Instant::now();
        let start = base_event("sculptor", 0.1, 0.1);
        scene.apply_event(start.clone(), rect, t0);
        let mut moved = start;
        moved.x = 0.6;
        moved.y = 0.5;
        moved.progress = Some(0.8);
        scene.apply_event(moved, rect, t0);

        for _ in 0..30 {
            scene.step(1.0 / 60.0, t0);
        }
        let cursor = scene.cursors.get("sculptor").expect("cursor exists");
        assert!((cursor.x - 600.0).abs() < 2.0);
        assert!((cursor.y - 500.0).abs() < 2.0);
        assert!(cursor.display_progress > 0.75);
    }

    #[test]
    fn autonomous_path_and_progress_ramp_and_auto_hive_lod() {
        let mut scene = SwarmSceneState::default();
        let rect = [0, 0, 1000, 1000];
        let t0 = Instant::now();
        for i in 0..14 {
            let mut ev = base_event(&format!("agent_{i:02}"), 0.1, 0.2);
            ev.path = vec![[0.1, 0.2], [0.5, 0.4], [0.8, 0.7]];
            ev.path_duration_ms = Some(500);
            ev.progress = Some(0.1);
            ev.progress_target = Some(0.95);
            ev.progress_duration_ms = Some(500);
            scene.apply_event(ev, rect, t0);
        }
        assert_eq!(scene.effective_lod(), SwarmCursorLod::Hive);
        for _ in 0..45 {
            scene.step(1.0 / 60.0, t0);
        }
        let c = scene.cursors.get("agent_00").expect("agent_00");
        assert!((c.x - 800.0).abs() < 4.0);
        assert!((c.y - 700.0).abs() < 4.0);
        assert!(c.display_progress > 0.94);

        let mut pills = vec![
            [300, 300, 200, 44],
            [320, 310, 200, 44],
            [310, 320, 200, 44],
        ];
        resolve_pill_repulsion(&mut pills, 1920, 1080, 6, 0);
        for i in 0..pills.len() {
            for j in (i + 1)..pills.len() {
                let a = pills[i];
                let b = pills[j];
                let ox = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
                let oy = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
                assert!(
                    ox <= 0 || oy <= 0,
                    "pills should not overlap: {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn maximized_header_dock_clears_caption_buttons_and_dodges_human_pointer() {
        let mut scene = SwarmSceneState::default();
        let windowed = [100, 80, 1280, 800];
        let maximized = [0, 0, 2948, 1976];
        let t0 = Instant::now();

        let mut lead = base_event("voxy-lead", 0.90, 0.095);
        lead.mood = Some(SwarmGoopMood::Work);
        lead.verb = Some("busy".into());
        lead.detail = Some("Rigging".into());
        lead.progress = Some(0.5);
        scene.apply_event(lead, windowed, t0);

        // Now maximize the DCC window to 2948x1976 @ 144 DPI (1.5x) without sending any new event!
        scene.step_interactive(0.016, t0, Some(maximized), 144, true, None);
        let c_max = scene.cursors.get("voxy-lead").expect("lead exists");
        // Must NOT drift down to 0.095 * 1976 = 188px; must stay in titlebar strip (< 52px)
        // and clear Windows caption buttons (> 210 DIP * 1.5 = 315px from right edge)!
        assert!(
            c_max.target_y < 52.0,
            "maximized header perch must stay in titlebar strip, got y={}",
            c_max.target_y
        );
        assert!(
            c_max.target_x <= 2948.0 - 310.0 && c_max.target_x > 2400.0,
            "maximized header perch must clear caption buttons without drifting inward, got x={}",
            c_max.target_x
        );
        let unhovered_x = c_max.target_x;
        let unhovered_y = c_max.target_y;

        // Move human mouse cursor directly over the docked companion -> must dodge & ghost-fade!
        for _ in 0..20 {
            scene.step_interactive(
                0.016,
                t0,
                Some(maximized),
                144,
                true,
                Some([unhovered_x as f32 + 4.0, unhovered_y as f32]),
            );
        }
        let c_hover = scene.cursors.get("voxy-lead").expect("lead hovered");
        assert!(
            c_hover.opacity < 0.25,
            "human pointer over companion must ghost-fade opacity (<0.25), got {}",
            c_hover.opacity
        );
        assert!(
            (c_hover.target_x - unhovered_x).abs() > 15.0,
            "header-docked companion must politely dodge human pointer"
        );

        // Transition back to resting Idle -> stale verb/detail/progress must clear cleanly!
        let mut idle_ev = base_event("voxy-lead", 0.93, 0.075);
        idle_ev.mood = Some(SwarmGoopMood::Idle);
        idle_ev.verb = None;
        idle_ev.detail = None;
        idle_ev.progress = None;
        scene.apply_event(idle_ev, maximized, t0);
        let c_idle = scene.cursors.get("voxy-lead").expect("lead idle");
        assert!(c_idle.verb.is_none());
        assert!(c_idle.detail.is_none());
        assert!(c_idle.target_progress.is_none());
    }

    #[test]
    fn eyes_track_cursor_and_active_operating_agent_stays_crisp_under_cursor() {
        let mut scene = SwarmSceneState::default();
        let t0 = Instant::now();
        let bounds = [0, 0, 1200, 900];
        let mut ev = base_event("blender-agent", 0.5, 0.5);
        ev.mood = Some(SwarmGoopMood::Work);
        ev.look_at = None;
        scene.apply_event(ev, bounds, t0);

        // Mouse to the right-bottom of the active agent: eyes must track toward (+x, +y)
        for _ in 0..20 {
            scene.step_interactive(0.016, t0, Some(bounds), 96, false, Some([850.0, 580.0]));
        }
        let c = scene.cursors.get("blender-agent").expect("active agent");
        assert!(
            c.look_dx > 0.35 && c.look_dy > 0.15,
            "eyes must follow mouse cursor, got look=({}, {})",
            c.look_dx,
            c.look_dy
        );

        // Mouse directly on top of an actively operating non-docked agent: must stay crisp!
        for _ in 0..20 {
            scene.step_interactive(0.016, t0, Some(bounds), 96, false, Some([600.0, 450.0]));
        }
        let c2 = scene.cursors.get("blender-agent").expect("active agent");
        assert!(
            c2.opacity > 0.95,
            "active operating agent must not ghost-fade under CUA cursor, got {}",
            c2.opacity
        );
    }
}
