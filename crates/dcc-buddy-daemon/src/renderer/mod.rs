//! Migrated Voxy / Swarm Cursors / OS overlay renderer and `OverlayRenderer` bridge.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dcc_buddy_protocol::skin::{
    SwarmCursorEffect, SwarmCursorEvent, SwarmCursorSpace, SwarmCursorTool, SwarmGoopCrown,
    SwarmGoopMood, SwarmOverlaySettings, SwarmSkinSpec,
};
use dcc_buddy_protocol::{
    BuddyRole, BuddyStatus, DaemonSnapshot, InteractionKind, SessionSnapshot,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub(crate) mod avatar;
#[cfg(windows)]
pub(crate) mod input_capture;
pub(crate) mod interrupt;
pub mod swarm_cursors;

pub use avatar::{AvatarExpression, BannerAvatar};
use interrupt::{interrupt_generation, interrupt_generation_changed};
use swarm_cursors::{SwarmOverlayConfig, SwarmOverlayHandle};

#[allow(dead_code)]
pub(crate) mod theme_tokens {
    include!(concat!(env!("OUT_DIR"), "/theme_tokens.rs"));
}

const MAX_DISPLAY_NAME_CHARS: usize = 80;

pub const TARGET_FRAME_THICKNESS_DIP: i32 = theme_tokens::FRAME_THICKNESS_DIP;
pub const TARGET_FRAME_GRADIENT_STEPS: usize = theme_tokens::FRAME_GRADIENT_STEPS;
pub const TARGET_FRAME_PULSE_PERIOD: Duration =
    Duration::from_millis(theme_tokens::FRAME_PULSE_PERIOD_MS);
pub const TARGET_FRAME_ALPHA_MIN: u8 = theme_tokens::FRAME_ALPHA_MIN;
pub const TARGET_FRAME_ALPHA_MAX: u8 = theme_tokens::FRAME_ALPHA_MAX;
pub const SHARED_CURSOR_THEME_ID: &str = theme_tokens::CURSOR_THEME_ID;
pub const SHARED_REDUCED_MOTION_POLICY: &str = theme_tokens::REDUCED_MOTION;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndicatorMotionPolicy {
    #[default]
    Auto,
    Reduce,
    Animate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedIndicatorMotion {
    Reduce,
    Animate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndicatorMotionSource {
    SystemPreference,
    SessionOverride,
    SafeFallback,
    PlatformUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct IndicatorMotionStatus {
    pub requested: IndicatorMotionPolicy,
    pub resolved: ResolvedIndicatorMotion,
    pub motion_enabled: bool,
    pub source: IndicatorMotionSource,
}

impl IndicatorMotionStatus {
    #[must_use]
    pub const fn resolve(requested: IndicatorMotionPolicy, system_animations: bool) -> Self {
        match requested {
            IndicatorMotionPolicy::Auto => Self::from_enabled(
                requested,
                system_animations,
                IndicatorMotionSource::SystemPreference,
            ),
            IndicatorMotionPolicy::Reduce => {
                Self::from_enabled(requested, false, IndicatorMotionSource::SessionOverride)
            }
            IndicatorMotionPolicy::Animate => {
                Self::from_enabled(requested, true, IndicatorMotionSource::SessionOverride)
            }
        }
    }

    #[must_use]
    pub const fn resolve_from_system(
        requested: IndicatorMotionPolicy,
        system_animations: Option<bool>,
    ) -> Self {
        match requested {
            IndicatorMotionPolicy::Auto => match system_animations {
                Some(enabled) => Self::resolve(requested, enabled),
                None => Self::from_enabled(requested, false, IndicatorMotionSource::SafeFallback),
            },
            IndicatorMotionPolicy::Reduce => Self::resolve(requested, false),
            IndicatorMotionPolicy::Animate => Self::resolve(requested, true),
        }
    }

    #[must_use]
    pub const fn platform_unavailable(requested: IndicatorMotionPolicy) -> Self {
        Self::from_enabled(requested, false, IndicatorMotionSource::PlatformUnavailable)
    }

    const fn from_enabled(
        requested: IndicatorMotionPolicy,
        motion_enabled: bool,
        source: IndicatorMotionSource,
    ) -> Self {
        Self {
            requested,
            resolved: if motion_enabled {
                ResolvedIndicatorMotion::Animate
            } else {
                ResolvedIndicatorMotion::Reduce
            },
            motion_enabled,
            source,
        }
    }
}

#[must_use]
pub fn breathing_frame_alpha(elapsed: Duration) -> u8 {
    let phase = elapsed.as_secs_f64() / TARGET_FRAME_PULSE_PERIOD.as_secs_f64();
    let wave = (phase * std::f64::consts::TAU).cos().mul_add(0.5, 0.5);
    f64::from(TARGET_FRAME_ALPHA_MIN)
        .mul_add(1.0 - wave, f64::from(TARGET_FRAME_ALPHA_MAX) * wave)
        .round() as u8
}

#[cfg(windows)]
#[must_use]
pub(crate) fn indicator_frame_alpha(motion: IndicatorMotionStatus, elapsed: Duration) -> u8 {
    if motion.motion_enabled {
        breathing_frame_alpha(elapsed)
    } else {
        TARGET_FRAME_ALPHA_MAX
    }
}

#[must_use]
pub fn target_frame_band_alpha(alpha: u8, band: usize) -> u8 {
    let remaining = TARGET_FRAME_GRADIENT_STEPS
        .saturating_sub(band)
        .min(TARGET_FRAME_GRADIENT_STEPS);
    let divisor = TARGET_FRAME_GRADIENT_STEPS * TARGET_FRAME_GRADIENT_STEPS;
    (usize::from(alpha) * remaining * remaining / divisor) as u8
}

#[must_use]
pub fn target_frame_band_insets(thickness: i32, band: usize) -> Option<(i32, i32)> {
    if thickness <= 0 || band >= TARGET_FRAME_GRADIENT_STEPS {
        return None;
    }
    let steps = TARGET_FRAME_GRADIENT_STEPS as i32;
    let outer = thickness * band as i32 / steps;
    let inner = thickness * (band as i32 + 1) / steps;
    Some((outer, inner))
}

#[cfg(windows)]
pub(crate) fn visible_target_frame_band(thickness: i32, band: usize) -> Option<(i32, i32)> {
    target_frame_band_insets(thickness, band).filter(|(outer, inner)| outer < inner)
}

#[cfg(windows)]
#[must_use]
pub(crate) fn target_frame_has_visible_band(thickness: i32) -> bool {
    (0..TARGET_FRAME_GRADIENT_STEPS)
        .any(|band| visible_target_frame_band(thickness, band).is_some())
}

#[derive(Debug, Clone)]
pub struct BannerTarget {
    pub process_id: u32,
    pub window_handle: u64,
    pub agent_name: String,
    pub application_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BannerColor {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

pub const SHARED_CURSOR_ACCENT: BannerColor = color_from_token(theme_tokens::CURSOR_ACCENT);

const fn color_from_token((red, green, blue): (u8, u8, u8)) -> BannerColor {
    BannerColor { red, green, blue }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum BannerActivity {
    Connecting,
    #[default]
    Ready,
    Observing,
    PointerInput,
    KeyboardInput,
    Navigating,
    Waiting,
    Recording,
    Stopping,
    Operating,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BannerBadge {
    Recording,
    LiveObservation,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct BannerIndicators {
    pub recording: bool,
    pub live_observation: bool,
}

impl BannerIndicators {
    #[must_use]
    pub const fn badges(self) -> [Option<BannerBadge>; 2] {
        [
            if self.recording {
                Some(BannerBadge::Recording)
            } else {
                None
            },
            if self.live_observation {
                Some(BannerBadge::LiveObservation)
            } else {
                None
            },
        ]
    }
}

impl BannerActivity {
    #[must_use]
    pub const fn presented_with(self, indicators: BannerIndicators) -> Self {
        if !matches!(self, Self::Ready) {
            return self;
        }
        if indicators.live_observation {
            Self::Observing
        } else if indicators.recording {
            Self::Recording
        } else {
            Self::Ready
        }
    }

    #[must_use]
    pub const fn color(self) -> BannerColor {
        match self {
            Self::Connecting | Self::Observing | Self::Navigating => {
                color_from_token(theme_tokens::STATUS_INFORMATION)
            }
            Self::Ready => color_from_token(theme_tokens::STATUS_READY),
            Self::PointerInput | Self::KeyboardInput | Self::Waiting | Self::Operating => {
                color_from_token(theme_tokens::STATUS_ACTION)
            }
            Self::Recording => color_from_token(theme_tokens::STATUS_RECORDING),
            Self::Stopping => color_from_token(theme_tokens::STATUS_STOPPING),
        }
    }

    #[must_use]
    pub(crate) const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Connecting,
            2 => Self::Observing,
            3 => Self::PointerInput,
            4 => Self::KeyboardInput,
            5 => Self::Navigating,
            6 => Self::Waiting,
            7 => Self::Recording,
            8 => Self::Stopping,
            9 => Self::Operating,
            _ => Self::Ready,
        }
    }

    #[must_use]
    pub(crate) fn localized_label(self, language_tag: &str) -> &'static str {
        let chinese = language_tag
            .split(['-', '_'])
            .next()
            .is_some_and(|language| language.eq_ignore_ascii_case("zh"));
        if chinese {
            match self {
                Self::Connecting => "正在连接…",
                Self::Ready => "已连接 · 等待操作",
                Self::Observing => "正在观察画面",
                Self::PointerInput => "正在使用鼠标",
                Self::KeyboardInput => "正在输入文本",
                Self::Navigating => "正在切换界面",
                Self::Waiting => "正在等待应用",
                Self::Recording => "正在录制",
                Self::Stopping => "正在停止…",
                Self::Operating => "正在操作",
            }
        } else {
            match self {
                Self::Connecting => "Connecting…",
                Self::Ready => "Connected · Ready",
                Self::Observing => "Observing screen",
                Self::PointerInput => "Using pointer",
                Self::KeyboardInput => "Entering text",
                Self::Navigating => "Navigating",
                Self::Waiting => "Waiting for application",
                Self::Recording => "Recording",
                Self::Stopping => "Stopping…",
                Self::Operating => "Operating",
            }
        }
    }
}

fn display_name(value: &str, fallback: &str) -> String {
    let value: String = value
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_DISPLAY_NAME_CHARS)
        .collect();
    if value.is_empty() {
        fallback.into()
    } else {
        value
    }
}

#[cfg(windows)]
#[allow(dead_code)]
fn system_language_tag() -> String {
    platform::system_language_tag()
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn system_language_tag() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "en".into())
}

impl BannerTarget {
    fn validate(&self) -> Result<(), IndicatorError> {
        if self.process_id == 0 || self.window_handle == 0 {
            return Err(IndicatorError::InvalidTarget(
                "control banner requires an exact process and window".into(),
            ));
        }
        display_name(&self.agent_name, "Agent");
        display_name(&self.application_name, "application");
        Ok(())
    }

    fn identity(&self) -> String {
        format!(
            "DCC Buddy · {} · {}",
            display_name(&self.agent_name, "Agent"),
            display_name(&self.application_name, "application")
        )
    }

    #[cfg(windows)]
    fn caption(&self) -> String {
        format!(
            "Voxy · {}",
            display_name(&self.application_name, "application")
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BannerStatus {
    pub backend: &'static str,
    pub healthy: bool,
    pub running: bool,
    pub last_error: Option<String>,
    pub failure: Option<BannerFailure>,
    pub visible: bool,
    pub target_frame_visible: bool,
    pub interrupted: bool,
    pub stop_key: &'static str,
    pub label: String,
    pub activity: BannerActivity,
    pub activity_label: String,
    pub recording: bool,
    pub live_observation: bool,
    pub placement: &'static str,
    pub color: BannerColor,
    pub motion: IndicatorMotionStatus,
    #[serde(skip)]
    pub avatar: BannerAvatar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BannerFailureKind {
    TargetLost,
    Backend,
    Rendering,
}

impl BannerFailureKind {
    #[must_use]
    pub const fn is_session_fatal(self) -> bool {
        !matches!(self, Self::Rendering)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BannerFailure {
    pub kind: BannerFailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Error)]
pub enum IndicatorError {
    #[error("invalid banner target: {0}")]
    InvalidTarget(String),
    #[error("control banner backend failed: {0}")]
    Backend(String),
    #[error("control banner capture exclusion blocked: {0}")]
    CaptureExclusion(String),
    #[error("control banner rendering degraded: {0}")]
    Rendering(String),
}

impl From<&IndicatorError> for BannerFailure {
    fn from(error: &IndicatorError) -> Self {
        Self {
            kind: match error {
                IndicatorError::InvalidTarget(_) => BannerFailureKind::TargetLost,
                IndicatorError::Backend(_) | IndicatorError::CaptureExclusion(_) => {
                    BannerFailureKind::Backend
                }
                IndicatorError::Rendering(_) => BannerFailureKind::Rendering,
            },
            message: error.to_string(),
        }
    }
}

pub struct ControlBanner {
    generation: u64,
    label: String,
    platform: platform::PlatformBanner,
}

const ACTIVITY_CODE_BITS: u32 = 8;
const ACTIVITY_CODE_MASK: u64 = (1 << ACTIVITY_CODE_BITS) - 1;

pub(crate) struct BannerActivitySignal {
    state: AtomicU64,
}

impl BannerActivitySignal {
    fn new(activity: BannerActivity) -> Self {
        Self {
            state: AtomicU64::new(u64::from(activity as u8)),
        }
    }

    fn load(&self) -> BannerActivity {
        BannerActivity::from_code((self.state.load(Ordering::Acquire) & ACTIVITY_CODE_MASK) as u8)
    }

    fn set(&self, activity: BannerActivity) -> u64 {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            let generation = (current >> ACTIVITY_CODE_BITS).wrapping_add(1);
            let next = (generation << ACTIVITY_CODE_BITS) | u64::from(activity as u8);
            match self.state.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    fn clear_if_current(&self, token: u64) {
        let ready = (token & !ACTIVITY_CODE_MASK) | u64::from(BannerActivity::Ready as u8);
        let _ = self
            .state
            .compare_exchange(token, ready, Ordering::AcqRel, Ordering::Acquire);
    }
}

#[must_use = "keep the guard alive for the duration of the visible operation"]
pub struct BannerActivityGuard {
    activity: Arc<BannerActivitySignal>,
    token: u64,
}

impl BannerActivityGuard {
    fn begin(activity: Arc<BannerActivitySignal>, next: BannerActivity) -> Self {
        let token = activity.set(next);
        Self { activity, token }
    }
}

impl Drop for BannerActivityGuard {
    fn drop(&mut self) {
        self.activity.clear_if_current(self.token);
    }
}

#[must_use = "keep the guard alive until exact-window desktop capture is published"]
pub struct BannerCaptureExclusionGuard {
    _platform: platform::PlatformCaptureExclusionGuard,
}

#[cfg(windows)]
#[must_use = "hold until native input cleanup and postcheck finish"]
pub struct BannerInputCursorGuard {
    _platform: platform::PlatformInputCursorGuard,
}

#[cfg(windows)]
#[derive(Clone)]
pub struct BannerInputSuppressionSource {
    platform: platform::PlatformInputSuppressionSource,
}

#[cfg(windows)]
#[must_use = "the native worker must hold this until input cleanup and postcheck finish"]
pub struct BannerInputSuppressionGuard {
    _platform: platform::PlatformInputSuppressionGuard,
}

#[cfg(windows)]
#[must_use = "hold through native key release and final input postcheck"]
pub struct BannerInputCaptureGuard {
    _platform: platform::cooperative_capture::OwnedEpoch,
}

#[cfg(windows)]
impl BannerInputSuppressionSource {
    pub fn execution_frame_visible(&self) -> bool {
        self.platform.execution_frame_visible()
    }
    pub fn begin_with_capture(
        &self,
        process_id: u32,
        window_handle: u64,
    ) -> Result<BannerInputCaptureGuard, IndicatorError> {
        Ok(BannerInputCaptureGuard {
            _platform: self
                .platform
                .begin_with_capture(process_id, window_handle)?,
        })
    }
    pub fn validate_active(&self) -> Result<(), IndicatorError> {
        self.platform.validate_active()
    }

    pub fn begin(
        &self,
        process_id: u32,
        window_handle: u64,
    ) -> Result<BannerInputSuppressionGuard, IndicatorError> {
        Ok(BannerInputSuppressionGuard {
            _platform: self.platform.begin(process_id, window_handle)?,
        })
    }
}

#[derive(Clone)]
pub struct BannerCaptureExclusionSource {
    platform: platform::PlatformCaptureExclusionSource,
}

impl BannerCaptureExclusionSource {
    pub fn validate_active(&self) -> Result<(), IndicatorError> {
        self.platform.validate_active()
    }

    pub fn begin(&self) -> Result<BannerCaptureExclusionGuard, IndicatorError> {
        Ok(BannerCaptureExclusionGuard {
            _platform: self.platform.begin()?,
        })
    }

    #[cfg(windows)]
    pub fn begin_input_cursor(&self) -> Result<BannerInputCursorGuard, IndicatorError> {
        Ok(BannerInputCursorGuard {
            _platform: self.platform.begin_input_cursor()?,
        })
    }
}

impl ControlBanner {
    pub fn start(target: BannerTarget) -> Result<Self, IndicatorError> {
        Self::start_with_motion(target, IndicatorMotionPolicy::Auto)
    }

    pub fn start_with_motion(
        target: BannerTarget,
        motion: IndicatorMotionPolicy,
    ) -> Result<Self, IndicatorError> {
        target.validate()?;
        let generation = interrupt_generation();
        let label = target.identity();
        let platform = platform::PlatformBanner::start(target, motion, generation)?;
        Ok(Self {
            generation,
            label,
            platform,
        })
    }

    #[must_use]
    pub fn status(&self) -> BannerStatus {
        let mut status = self.platform.status();
        status.interrupted = self.interrupted();
        status.label = self.label.clone();
        status
    }

    #[must_use]
    pub fn interrupted(&self) -> bool {
        interrupt_generation_changed(self.generation, interrupt_generation())
            || self.platform.interrupted()
    }

    pub fn set_activity(&self, activity: BannerActivity) {
        self.platform.set_activity(activity);
    }

    pub fn begin_activity(&self, activity: BannerActivity) -> BannerActivityGuard {
        BannerActivityGuard::begin(self.platform.activity_handle(), activity)
    }

    #[must_use]
    pub fn capture_exclusion_source(&self) -> BannerCaptureExclusionSource {
        BannerCaptureExclusionSource {
            platform: self.platform.capture_exclusion_source(),
        }
    }

    #[cfg(windows)]
    #[must_use]
    pub fn input_suppression_source(&self) -> BannerInputSuppressionSource {
        BannerInputSuppressionSource {
            platform: self.platform.input_suppression_source(),
        }
    }

    pub fn begin_capture_exclusion(&self) -> Result<BannerCaptureExclusionGuard, IndicatorError> {
        Ok(BannerCaptureExclusionGuard {
            _platform: self.platform.begin_capture_exclusion()?,
        })
    }

    pub fn set_recording(&self, recording: bool) {
        self.platform.set_recording(recording);
    }

    pub fn set_live_observation(&self, live_observation: bool) {
        self.platform.set_live_observation(live_observation);
    }
}

#[allow(dead_code)]
#[cfg(windows)]
pub(crate) mod platform;

#[allow(dead_code)]
#[cfg(not(windows))]
pub(crate) mod platform {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{
        BannerActivity, BannerActivitySignal, BannerAvatar, BannerFailure, BannerFailureKind,
        BannerIndicators, BannerStatus, BannerTarget, IndicatorError, IndicatorMotionPolicy,
        IndicatorMotionStatus, system_language_tag,
    };

    pub(crate) fn set_active_frame_accent_rgb(_r: u8, _g: u8, _b: u8) {}

    #[derive(Clone)]
    pub(super) struct PlatformCaptureExclusionSource;

    impl PlatformCaptureExclusionSource {
        pub(super) fn validate_active(&self) -> Result<(), IndicatorError> {
            Ok(())
        }

        pub(super) fn begin(&self) -> Result<PlatformCaptureExclusionGuard, IndicatorError> {
            Ok(PlatformCaptureExclusionGuard)
        }
    }

    pub(super) struct PlatformBanner {
        activity: Arc<BannerActivitySignal>,
        recording: AtomicBool,
        live_observation: AtomicBool,
        motion: IndicatorMotionStatus,
    }

    pub(super) struct PlatformCaptureExclusionGuard;

    impl PlatformBanner {
        pub(super) fn start(
            _target: BannerTarget,
            motion: IndicatorMotionPolicy,
            _generation: u64,
        ) -> Result<Self, IndicatorError> {
            Ok(Self {
                activity: Arc::new(BannerActivitySignal::new(BannerActivity::Ready)),
                recording: AtomicBool::new(false),
                live_observation: AtomicBool::new(false),
                motion: IndicatorMotionStatus::platform_unavailable(motion),
            })
        }

        pub(super) fn status(&self) -> BannerStatus {
            let indicators = BannerIndicators {
                recording: self.recording.load(Ordering::Acquire),
                live_observation: self.live_observation.load(Ordering::Acquire),
            };
            let activity = self.activity.load().presented_with(indicators);
            BannerStatus {
                backend: "unavailable",
                healthy: false,
                running: false,
                last_error: Some("no native control-banner presenter is available".into()),
                failure: Some(BannerFailure {
                    kind: BannerFailureKind::Backend,
                    message: "no native control-banner presenter is available".into(),
                }),
                visible: false,
                target_frame_visible: false,
                interrupted: false,
                stop_key: "Escape",
                label: String::new(),
                activity,
                activity_label: activity.localized_label(&system_language_tag()).into(),
                recording: indicators.recording,
                live_observation: indicators.live_observation,
                placement: "unavailable",
                color: activity.color(),
                motion: self.motion,
                avatar: BannerAvatar::from_activity(activity, self.motion.motion_enabled),
            }
        }

        pub(super) fn interrupted(&self) -> bool {
            false
        }

        pub(super) fn set_activity(&self, activity: BannerActivity) {
            self.activity.set(activity);
        }

        pub(super) fn capture_exclusion_source(&self) -> PlatformCaptureExclusionSource {
            PlatformCaptureExclusionSource
        }

        pub(super) fn begin_capture_exclusion(
            &self,
        ) -> Result<PlatformCaptureExclusionGuard, IndicatorError> {
            Ok(PlatformCaptureExclusionGuard)
        }

        pub(super) fn activity_handle(&self) -> Arc<BannerActivitySignal> {
            Arc::clone(&self.activity)
        }

        pub(super) fn set_recording(&self, recording: bool) {
            self.recording.store(recording, Ordering::Release);
        }

        pub(super) fn set_live_observation(&self, live_observation: bool) {
            self.live_observation
                .store(live_observation, Ordering::Release);
        }
    }
}

#[cfg(target_os = "macos")]
pub mod macos_frame;

// ============================================================================
// OverlayRenderer Bridge (Reducer -> Native / Headless Overlay)
// ============================================================================

/// Abstracts overlay presentation so `dcc-buddy-daemon` runs identically in
/// `--headless` CI / Linux environments and on native desktop sessions.
pub trait OverlayRenderer: Send + Sync {
    fn is_headless(&self) -> bool;
    fn on_snapshot(&self, snapshot: &DaemonSnapshot);
    fn yield_overlay(&self, hwnd: Option<u64>, timeout: Duration) -> bool;
    fn restore_overlay(&self);
}

/// Zero-UI renderer used with `--headless` and deterministic unit tests.
#[derive(Debug, Default)]
pub struct HeadlessRenderer {
    yielded: AtomicBool,
    snapshot_updates: AtomicU64,
    last_yield_hwnd: Mutex<Option<u64>>,
}

impl HeadlessRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_yielded(&self) -> bool {
        self.yielded.load(Ordering::Acquire)
    }

    pub fn snapshot_updates(&self) -> u64 {
        self.snapshot_updates.load(Ordering::Acquire)
    }

    pub fn last_yield_hwnd(&self) -> Option<u64> {
        self.last_yield_hwnd.lock().ok().and_then(|g| *g)
    }
}

impl OverlayRenderer for HeadlessRenderer {
    fn is_headless(&self) -> bool {
        true
    }

    fn on_snapshot(&self, _snapshot: &DaemonSnapshot) {
        self.snapshot_updates.fetch_add(1, Ordering::Relaxed);
    }

    fn yield_overlay(&self, hwnd: Option<u64>, _timeout: Duration) -> bool {
        if let Ok(mut g) = self.last_yield_hwnd.lock() {
            *g = hwnd;
        }
        self.yielded.store(true, Ordering::Release);
        true
    }

    fn restore_overlay(&self) {
        self.yielded.store(false, Ordering::Release);
    }
}

pub const PRIMARY_COMPANION_AGENT_ID: &str = "voxy-primary";
pub const DESKTOP_STAGE_HWND: u64 = 0;
const RESTING_PERCH_X: f64 = 0.93;
const RESTING_PERCH_Y: f64 = 0.075;
const RESTING_LATCH_ANCHOR: [f32; 2] = [0.93, 0.035];
const DESKTOP_CENTER_STAGE_X: f64 = 0.50;
const DESKTOP_CENTER_STAGE_Y: f64 = 0.42;
const DESKTOP_CONDUCTOR_PERCH_Y: f64 = 0.048;
const DISPATCH_TRAVEL_WINDOW_MS: u64 = 700;
const CHILD_REVEAL_DELAY_MS: u64 = 560;
const ARRIVAL_HANDOFF_WINDOW_MS: u64 = 1_500;
/// Window-normalized landing point where a dispatched child agent enters its target window.
const ARRIVAL_POINT: [f64; 2] = [0.50, 0.22];

#[cfg(windows)]
fn is_valid_target_window(hwnd: u64) -> bool {
    if hwnd == 0 {
        return false;
    }
    let raw = windows::Win32::Foundation::HWND(hwnd as usize as *mut _);
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(raw)).as_bool() }
}

#[cfg(windows)]
fn query_window_center_screen_px(hwnd: u64) -> Option<(f64, f64)> {
    if hwnd == 0 {
        return None;
    }
    let raw = windows::Win32::Foundation::HWND(hwnd as usize as *mut _);
    let mut rect = windows::Win32::Foundation::RECT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(raw, &mut rect) }.ok()?;
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some((
        f64::from(rect.left) + f64::from(w) * 0.5,
        f64::from(rect.top) + f64::from(h) * 0.22,
    ))
}

#[cfg(not(windows))]
fn is_valid_target_window(hwnd: u64) -> bool {
    hwnd != 0
}

#[cfg(not(windows))]
fn query_window_center_screen_px(_hwnd: u64) -> Option<(f64, f64)> {
    None
}

/// Native OS overlay renderer backed by the migrated `swarm_cursors` engine.
///
/// Consolidates multiple concurrent Lead sessions into a single primary companion
/// (`PRIMARY_COMPANION_AGENT_ID`) per target window, supports a Desktop Stage
/// Master Leader (`DESKTOP_STAGE_HWND = 0`) that appears in screen center to plan
/// and split-dispatch per-app agents (e.g. OBS / Blender / Maya stationed standby),
/// and yields per-HWND without clearing spring state or blinking sibling windows.
pub struct NativeOverlayRenderer {
    skin: SwarmSkinSpec,
    capture_visible: bool,
    yielded_all: AtomicBool,
    yielded_hwnds: Mutex<HashSet<u64>>,
    overlays: Mutex<HashMap<u64, SwarmOverlayHandle>>,
    active_agents_by_hwnd: Mutex<HashMap<u64, HashSet<String>>>,
    last_snapshot: Mutex<Option<DaemonSnapshot>>,
}

impl NativeOverlayRenderer {
    pub fn new(skin_spec: Option<&str>) -> Self {
        Self::with_options(skin_spec, false)
    }

    pub fn with_options(skin_spec: Option<&str>, capture_visible: bool) -> Self {
        let skin = swarm_cursors::resolve_skin_spec(skin_spec).unwrap_or_default();
        Self {
            skin,
            capture_visible,
            yielded_all: AtomicBool::new(false),
            yielded_hwnds: Mutex::new(HashSet::new()),
            overlays: Mutex::new(HashMap::new()),
            active_agents_by_hwnd: Mutex::new(HashMap::new()),
            last_snapshot: Mutex::new(None),
        }
    }

    /// Pure planner converting a [`DaemonSnapshot`] into per-HWND cursor events.
    ///
    /// Guarantees:
    /// 1. **Desktop Master Leader (`hwnd = 0`)**: Root `Lead` sessions without a window
    ///    `hwnd` appear in screen center `(0.50, 0.42)` while analyzing/planning a task,
    ///    physically split out child agents toward target windows, and glide up to the
    ///    top-center conductor perch `(0.50, 0.048)` once per-window agents are stationed.
    /// 2. **Per-window stationed agents + Lead coalescing**: Each target window `hwnd`
    ///    elects one primary stationed companion (`voxy-primary-{hwnd:x}`), coalescing
    ///    duplicate emitters on the same window while allowing stationed standby ("待命")
    ///    across multiple apps (e.g. OBS + Blender + Maya) while their parent coordinator
    ///    is active.
    /// 3. **Single resting Idle companion**: Once all sessions return to `Idle`, only the
    ///    single focused / most recently updated window retains a quiet resting companion
    ///    at the top-right perch ("原始状态").
    pub(crate) fn plan_overlay_events_with_filter<F>(
        snapshot: &DaemonSnapshot,
        mut hwnd_valid: F,
    ) -> BTreeMap<u64, Vec<SwarmCursorEvent>>
    where
        F: FnMut(u64) -> bool,
    {
        let mut by_hwnd: BTreeMap<u64, Vec<SwarmCursorEvent>> = BTreeMap::new();
        let focus_hwnd = snapshot
            .active_focus
            .as_ref()
            .and_then(|t| t.hwnd)
            .filter(|&h| hwnd_valid(h));

        let active_session_ids: HashSet<&str> = snapshot
            .sessions
            .iter()
            .filter(|s| s.status != BuddyStatus::Idle)
            .map(|s| s.session.as_str())
            .collect();

        let mut desktop_leads: Vec<&SessionSnapshot> = Vec::new();
        let mut sessions_by_hwnd: BTreeMap<u64, Vec<&SessionSnapshot>> = BTreeMap::new();
        for session in &snapshot.sessions {
            let raw_hwnd = session.target.as_ref().and_then(|t| t.hwnd).unwrap_or(0);
            if raw_hwnd == 0 {
                if session.parent.is_none() && session.role == BuddyRole::Lead {
                    desktop_leads.push(session);
                }
                continue;
            }
            if hwnd_valid(raw_hwnd) {
                sessions_by_hwnd.entry(raw_hwnd).or_default().push(session);
            }
        }

        // Elect one primary stationed representative per HWND, and place any extra active
        // concurrent sessions on the same HWND as sub-agents budding from that primary.
        // Crucially, a session whose parent is ALSO a candidate on this same HWND is a
        // local child (e.g. LookDev under Blender Agent, Animator under Maya Agent) and
        // must NEVER steal the primary slot from its parent, otherwise the primary body
        // flips identity and duplicates the parent's pill during the split transition.
        let mut primary_per_hwnd: BTreeMap<u64, &SessionSnapshot> = BTreeMap::new();
        let mut any_active_window = false;
        for (&hwnd, candidates) in &sessions_by_hwnd {
            let candidate_ids: HashSet<&str> =
                candidates.iter().map(|s| s.session.as_str()).collect();
            let primary = candidates.iter().copied().max_by_key(|s| {
                let is_local_child = s
                    .parent
                    .as_deref()
                    .is_some_and(|p| candidate_ids.contains(p));
                let under_active_parent = !is_local_child
                    && s.parent
                        .as_deref()
                        .is_some_and(|p| active_session_ids.contains(p));
                (
                    u8::from(s.status != BuddyStatus::Idle),
                    u8::from(!is_local_child),
                    u8::from(under_active_parent),
                    // Dispatched persona agents (with an external parent) own the window's body
                    // over generic unparented tool sessions such as `dcc-cua` host sessions.
                    u8::from(s.parent.is_some()),
                    u8::from(s.role == BuddyRole::Lead),
                    s.status.priority(),
                    std::cmp::Reverse(s.spawned_at_ms),
                    s.updated_at_ms,
                )
            });
            let Some(primary_session) = primary else {
                continue;
            };

            let mut slot_counter: u8 = 0;
            for &other in candidates {
                if other.session == primary_session.session {
                    continue;
                }
                let is_sub = other.role != BuddyRole::Lead || other.parent.is_some();
                if is_sub && other.status != BuddyStatus::Idle {
                    slot_counter = slot_counter.saturating_add(1).min(10);
                    let mut ev = Self::session_to_cursor_event_with_slot(other, slot_counter);
                    ev.parent_id = Some(Self::lead_agent_id_for_hwnd(hwnd));
                    by_hwnd.entry(hwnd).or_default().push(ev);
                }
            }

            if primary_session.status != BuddyStatus::Idle || by_hwnd.contains_key(&hwnd) {
                any_active_window = true;
            }
            primary_per_hwnd.insert(hwnd, primary_session);
        }

        // Desktop Stage Master Leader (`hwnd = 0`) + visible split-out dispatch travelers!
        let chosen_desktop_lead = desktop_leads.iter().copied().max_by_key(|s| {
            (
                u8::from(s.status != BuddyStatus::Idle),
                s.status.priority(),
                s.updated_at_ms,
                s.spawned_at_ms,
            )
        });
        let desktop_lead_active =
            chosen_desktop_lead.is_some_and(|lead| lead.status != BuddyStatus::Idle);
        let any_active_anywhere = any_active_window || desktop_lead_active;

        if let Some(d_lead) = chosen_desktop_lead
            && d_lead.status != BuddyStatus::Idle
        {
            let mut ev = Self::session_to_cursor_event(d_lead);
            ev.agent_id = Self::lead_agent_id_for_hwnd(DESKTOP_STAGE_HWND);
            ev.window_handle = Some(DESKTOP_STAGE_HWND);
            ev.parent_id = None;
            ev.crown = Some(SwarmGoopCrown::Spark);
            ev.latch_anchor = None;

            let explicit_rect = d_lead
                .target
                .as_ref()
                .and_then(|t| t.rect)
                .filter(|r| r.width >= 0.0 && r.height >= 0.0 && (r.x != 0.0 || r.y != 0.0));
            if let Some(r) = explicit_rect {
                let cx = r.x + r.width * 0.5;
                let cy = r.y + r.height * 0.5;
                ev.space = if cx > 1.0 || cy > 1.0 {
                    SwarmCursorSpace::ScreenPx
                } else {
                    SwarmCursorSpace::WindowNormalized
                };
                ev.x = cx;
                ev.y = cy;
            } else if d_lead.status == BuddyStatus::Idle {
                ev.space = SwarmCursorSpace::WindowNormalized;
                ev.x = RESTING_PERCH_X;
                ev.y = RESTING_PERCH_Y;
                ev.name = Some("Voxy".to_owned());
            } else if primary_per_hwnd.is_empty() {
                // Newly received task before window agents are stationed -> center stage!
                ev.space = SwarmCursorSpace::WindowNormalized;
                ev.x = DESKTOP_CENTER_STAGE_X;
                ev.y = DESKTOP_CENTER_STAGE_Y;
            } else {
                // Window agents stationed -> glide up to top-center conductor bridge!
                ev.space = SwarmCursorSpace::WindowNormalized;
                ev.x = DESKTOP_CENTER_STAGE_X;
                ev.y = DESKTOP_CONDUCTOR_PERCH_Y;
            }
            by_hwnd.entry(DESKTOP_STAGE_HWND).or_default().push(ev);

            // Emit short-lived split-out travelers on Desktop Stage for freshly dispatched child agents
            for (&child_hwnd, &primary) in &primary_per_hwnd {
                if primary.parent.as_deref() == Some(d_lead.session.as_str())
                    && snapshot.timestamp_ms.saturating_sub(primary.spawned_at_ms)
                        <= DISPATCH_TRAVEL_WINDOW_MS
                {
                    let dst = primary
                        .target
                        .as_ref()
                        .and_then(|t| t.rect)
                        .filter(|r| r.width > 0.0 && r.height > 0.0)
                        .map(|r| {
                            (
                                r.x + r.width * ARRIVAL_POINT[0],
                                r.y + r.height * ARRIVAL_POINT[1],
                            )
                        })
                        .or_else(|| query_window_center_screen_px(child_hwnd));
                    if let Some((dx, dy)) = dst {
                        let spec = primary.role.spec();
                        let sp = if dx > 1.0 || dy > 1.0 {
                            SwarmCursorSpace::ScreenPx
                        } else {
                            SwarmCursorSpace::WindowNormalized
                        };
                        by_hwnd
                            .entry(DESKTOP_STAGE_HWND)
                            .or_default()
                            .push(SwarmCursorEvent {
                                agent_id: format!("dispatch-travel-{}", primary.session),
                                name: Some(primary.label.clone()),
                                avatar: None,
                                color: Some(spec.primary_hex.to_owned()),
                                window_handle: Some(DESKTOP_STAGE_HWND),
                                space: sp,
                                x: dx,
                                y: dy,
                                highlight_rect: None,
                                zone_rect: None,
                                rubber_band_from: None,
                                handoff_from: None,
                                role: Some(format!("{:?}", primary.role).to_lowercase()),
                                tool: SwarmCursorTool::Pointer,
                                verb: primary
                                    .detail
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|d| !d.is_empty() && d.chars().count() <= 34)
                                    .map(str::to_owned),
                                detail: primary.detail.clone(),
                                progress: None,
                                progress_target: None,
                                progress_duration_ms: None,
                                path: Vec::new(),
                                path_duration_ms: None,
                                effect: SwarmCursorEffect::Trail,
                                mood: Some(SwarmGoopMood::Shy),
                                crown: None,
                                latch_anchor: None,
                                look_at: None,
                                radius: Some(f32::from(spec.default_radius_pt)),
                                parent_id: Some(Self::lead_agent_id_for_hwnd(DESKTOP_STAGE_HWND)),
                                signal: None,
                                keys: Vec::new(),
                                ttl_ms: Some(1_000),
                                remove: false,
                            });
                    }
                }
            }
        }

        let resting_idle_hwnd: Option<u64> = if any_active_anywhere {
            None
        } else {
            focus_hwnd
                .filter(|fh| primary_per_hwnd.contains_key(fh))
                .or_else(|| {
                    primary_per_hwnd
                        .iter()
                        .max_by_key(|(_, s)| (s.updated_at_ms, s.spawned_at_ms))
                        .map(|(&hwnd, _)| hwnd)
                })
        };

        for (hwnd, primary) in primary_per_hwnd {
            let window_has_active_subs = by_hwnd.contains_key(&hwnd);
            let stationed_under_active_parent = primary
                .parent
                .as_deref()
                .is_some_and(|p| active_session_ids.contains(p));
            let should_render = primary.status != BuddyStatus::Idle
                || window_has_active_subs
                || stationed_under_active_parent
                || resting_idle_hwnd == Some(hwnd);
            if !should_render {
                continue;
            }
            let mut ev = Self::session_to_cursor_event(primary);
            ev.agent_id = Self::lead_agent_id_for_hwnd(hwnd);
            ev.parent_id = None;
            if ev.x.is_nan() {
                // The window's own agent never orbits anyone: hold its last work position.
                ev.y = 0.0;
            }
            let child_age_ms = snapshot.timestamp_ms.saturating_sub(primary.spawned_at_ms);
            // While the desktop Director's split-out traveler is still flying across the screen,
            // keep the child hidden so exactly one body travels; it then "lands" in its window.
            if desktop_lead_active
                && primary.parent.is_some()
                && primary.parent.as_deref() == chosen_desktop_lead.map(|d| d.session.as_str())
                && child_age_ms < CHILD_REVEAL_DELAY_MS
            {
                continue;
            }
            if primary.status == BuddyStatus::Idle {
                if stationed_under_active_parent {
                    // Stationed Standby: keep its distinct role persona, color, and caller detail.
                    let standby_tag = primary
                        .detail
                        .as_deref()
                        .map(str::trim)
                        .filter(|d| !d.is_empty() && d.chars().count() <= 34)
                        .map(str::to_owned);
                    ev.verb = standby_tag;
                    ev.detail = primary.detail.clone();
                    ev.x = f64::NAN;
                    ev.y = 0.0;
                    ev.latch_anchor = None;
                } else {
                    // Final quiet resting companion ("原始状态")
                    ev.name = Some("Voxy".to_owned());
                }
            }
            if primary.parent.is_some() && child_age_ms <= ARRIVAL_HANDOFF_WINDOW_MS {
                ev.handoff_from = Some(ARRIVAL_POINT);
            }
            by_hwnd.entry(hwnd).or_default().insert(0, ev);
        }

        by_hwnd
    }

    pub(crate) fn lead_agent_id_for_hwnd(hwnd: u64) -> String {
        format!("{PRIMARY_COMPANION_AGENT_ID}-{hwnd:x}")
    }

    fn session_to_cursor_event(session: &SessionSnapshot) -> SwarmCursorEvent {
        Self::session_to_cursor_event_with_slot(session, 1)
    }

    fn session_to_cursor_event_with_slot(
        session: &SessionSnapshot,
        sub_header_slot: u8,
    ) -> SwarmCursorEvent {
        let spec = session.role.spec();
        let is_sub = session.role != BuddyRole::Lead || session.parent.is_some();

        // Distinguish specific UI element / selection rectangles from full-window bounds.
        let element_rect =
            session.target.as_ref().and_then(|t| t.rect).filter(|r| {
                r.width > 0.0 && r.height > 0.0 && (r.width < 920.0 || r.height < 680.0)
            });

        if session.status == BuddyStatus::Idle {
            return SwarmCursorEvent {
                agent_id: session.session.clone(),
                name: Some(session.label.clone()),
                avatar: None,
                color: Some(spec.primary_hex.to_owned()),
                window_handle: session.target.as_ref().and_then(|t| t.hwnd),
                space: SwarmCursorSpace::WindowNormalized,
                x: RESTING_PERCH_X,
                y: RESTING_PERCH_Y,
                highlight_rect: None,
                zone_rect: None,
                rubber_band_from: None,
                handoff_from: None,
                role: Some(format!("{:?}", session.role).to_lowercase()),
                tool: SwarmCursorTool::Pointer,
                verb: None,
                detail: None,
                progress: None,
                progress_target: None,
                progress_duration_ms: None,
                path: Vec::new(),
                path_duration_ms: None,
                effect: SwarmCursorEffect::None,
                mood: Some(SwarmGoopMood::Idle),
                crown: None,
                latch_anchor: Some([
                    RESTING_LATCH_ANCHOR[0] as f64,
                    RESTING_LATCH_ANCHOR[1] as f64,
                ]),
                look_at: None,
                radius: Some(f32::from(spec.default_radius_pt)),
                parent_id: session.parent.clone(),
                signal: None,
                keys: Vec::new(),
                ttl_ms: None,
                remove: false,
            };
        }

        let interaction_rect = session
            .active_interaction
            .as_ref()
            .and_then(|i| i.target.rect)
            .filter(|r| r.width > 0.0 && r.height > 0.0 && r.width < 900.0 && r.height < 700.0);
        let explicit_point = session
            .active_interaction
            .as_ref()
            .and_then(|i| match &i.kind {
                InteractionKind::Drag { to, .. } => Some((to.x, to.y)),
                _ => i
                    .target
                    .rect
                    .map(|r| (r.x + r.width * 0.5, r.y + r.height * 0.5)),
            })
            .or_else(|| element_rect.map(|r| (r.x + r.width * 0.5, r.y + r.height * 0.5)));

        let (x, y, space, latch_anchor) = if let Some((px, py)) = explicit_point {
            let sp = if px > 1.0 || py > 1.0 {
                SwarmCursorSpace::ScreenPx
            } else {
                SwarmCursorSpace::WindowNormalized
            };
            (px, py, sp, None)
        } else if is_sub {
            // Helper sub-agents without their own work point gather around their parent's live
            // work point (`x = NaN` follow sentinel, `y` = orbit slot) instead of lining up in
            // the window header, so the team visibly works where the operation happens.
            (
                f64::NAN,
                f64::from(sub_header_slot.clamp(1, 10)),
                SwarmCursorSpace::WindowNormalized,
                None,
            )
        } else {
            // Active Lead between operations: hold its last work position (`x = NaN, y = 0`
            // sentinel) instead of snapping back to the header after every click/drag.
            (f64::NAN, 0.0, SwarmCursorSpace::WindowNormalized, None)
        };

        let mood = match session.status {
            BuddyStatus::Idle => SwarmGoopMood::Idle,
            BuddyStatus::Capture | BuddyStatus::Search => SwarmGoopMood::Look,
            BuddyStatus::Busy => SwarmGoopMood::Work,
            BuddyStatus::Connecting => SwarmGoopMood::Shy,
            BuddyStatus::Done => SwarmGoopMood::Happy,
            BuddyStatus::Failed => SwarmGoopMood::Warn,
        };

        let (tool, effect, signal, keys, rubber_band_from) =
            match session.active_interaction.as_ref() {
                Some(inter) => match &inter.kind {
                    InteractionKind::Click { .. } => (
                        SwarmCursorTool::Click,
                        SwarmCursorEffect::Pulse,
                        Some(dcc_buddy_protocol::skin::SwarmSignalSlot {
                            impression: dcc_buddy_protocol::skin::SwarmCursorImpression::Click,
                            badge: inter.target.label.clone(),
                            ..Default::default()
                        }),
                        Vec::new(),
                        None,
                    ),
                    InteractionKind::Drag { from, .. } => (
                        SwarmCursorTool::Drag,
                        SwarmCursorEffect::Trail,
                        Some(dcc_buddy_protocol::skin::SwarmSignalSlot {
                            impression: dcc_buddy_protocol::skin::SwarmCursorImpression::Grab,
                            badge: inter.target.label.clone(),
                            ..Default::default()
                        }),
                        Vec::new(),
                        Some([from.x, from.y]),
                    ),
                    InteractionKind::Type { text_len } => {
                        let parsed_keys =
                            Self::extract_type_keys(inter.target.label.as_deref(), *text_len);
                        (
                            SwarmCursorTool::Type,
                            SwarmCursorEffect::KeyCombo,
                            Some(dcc_buddy_protocol::skin::SwarmSignalSlot {
                                impression: dcc_buddy_protocol::skin::SwarmCursorImpression::Type,
                                badge: inter.target.label.clone(),
                                ..Default::default()
                            }),
                            parsed_keys,
                            None,
                        )
                    }
                    InteractionKind::LongPress { .. } => (
                        SwarmCursorTool::Brush,
                        SwarmCursorEffect::Pulse,
                        Some(dcc_buddy_protocol::skin::SwarmSignalSlot {
                            impression: dcc_buddy_protocol::skin::SwarmCursorImpression::Sculpt,
                            badge: inter.target.label.clone(),
                            ..Default::default()
                        }),
                        Vec::new(),
                        None,
                    ),
                    InteractionKind::Scrub { value } => (
                        SwarmCursorTool::RigAxis,
                        SwarmCursorEffect::RubberBand,
                        Some(dcc_buddy_protocol::skin::SwarmSignalSlot {
                            impression: dcc_buddy_protocol::skin::SwarmCursorImpression::Smooth,
                            badge: inter
                                .target
                                .label
                                .clone()
                                .or_else(|| Some(format!("{value:.2}"))),
                            intensity: Some((*value as f32).clamp(0.0, 1.0)),
                            ..Default::default()
                        }),
                        Vec::new(),
                        None,
                    ),
                },
                None => match session.status {
                    // Screenshot / observation: a laser sweep runs across the window.
                    BuddyStatus::Capture => (
                        SwarmCursorTool::Inspect,
                        SwarmCursorEffect::Scan,
                        None,
                        Vec::new(),
                        None,
                    ),
                    // Searching skills/tools/UI: radar rings + orbiting probes.
                    BuddyStatus::Search => (
                        SwarmCursorTool::Inspect,
                        SwarmCursorEffect::Seek,
                        None,
                        Vec::new(),
                        None,
                    ),
                    // Loading a skill / connecting to an app: voxels assemble into the agent.
                    BuddyStatus::Connecting => (
                        SwarmCursorTool::Pointer,
                        SwarmCursorEffect::Assemble,
                        None,
                        Vec::new(),
                        None,
                    ),
                    BuddyStatus::Done => (
                        SwarmCursorTool::Pointer,
                        SwarmCursorEffect::None,
                        Some(dcc_buddy_protocol::skin::SwarmSignalSlot {
                            impression: dcc_buddy_protocol::skin::SwarmCursorImpression::Done,
                            ..Default::default()
                        }),
                        Vec::new(),
                        None,
                    ),
                    BuddyStatus::Failed => (
                        SwarmCursorTool::Pointer,
                        SwarmCursorEffect::None,
                        Some(dcc_buddy_protocol::skin::SwarmSignalSlot {
                            impression: dcc_buddy_protocol::skin::SwarmCursorImpression::Warn,
                            ..Default::default()
                        }),
                        Vec::new(),
                        None,
                    ),
                    _ => (
                        SwarmCursorTool::Pointer,
                        SwarmCursorEffect::None,
                        None,
                        Vec::new(),
                        None,
                    ),
                },
            };

        let look_at = interaction_rect
            .or(element_rect)
            .map(|r| [r.x + r.width * 0.5, r.y + r.height * 0.5])
            .or_else(|| explicit_point.map(|(px, py)| [px, py]));

        SwarmCursorEvent {
            agent_id: session.session.clone(),
            name: Some(session.label.clone()),
            avatar: None,
            color: Some(spec.primary_hex.to_owned()),
            window_handle: session.target.as_ref().and_then(|t| t.hwnd),
            space,
            x,
            y,
            highlight_rect: interaction_rect
                .or(element_rect)
                .map(|r| [r.x, r.y, r.width, r.height]),
            zone_rect: None,
            rubber_band_from,
            handoff_from: None,
            role: Some(format!("{:?}", session.role).to_lowercase()),
            tool,
            verb: session
                .detail
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty() && d.chars().count() <= 34)
                .map(str::to_owned)
                .or_else(|| {
                    (session.status != BuddyStatus::Idle)
                        .then(|| session.status.as_str().to_owned())
                }),
            detail: session.detail.clone(),
            progress: session.progress,
            progress_target: None,
            progress_duration_ms: None,
            path: Vec::new(),
            path_duration_ms: None,
            effect,
            mood: Some(mood),
            crown: Some(match session.role {
                BuddyRole::Lead => SwarmGoopCrown::Spark,
                BuddyRole::Lookdev => SwarmGoopCrown::Cam,
                BuddyRole::Model | BuddyRole::Skin => SwarmGoopCrown::Clay,
                BuddyRole::Rig | BuddyRole::Anim => SwarmGoopCrown::Joint,
                BuddyRole::Param | BuddyRole::Code => SwarmGoopCrown::Node,
            }),
            latch_anchor,
            look_at,
            radius: Some(f32::from(spec.default_radius_pt)),
            parent_id: session.parent.clone(),
            signal,
            keys,
            ttl_ms: None,
            remove: false,
        }
    }

    /// Extract floating keycap / typed-text ink tokens from an `InteractionKind::Type` target label.
    fn extract_type_keys(label: Option<&str>, text_len: usize) -> Vec<String> {
        if let Some(raw) = label.map(str::trim).filter(|s| !s.is_empty()) {
            if raw.contains('+') && raw.chars().count() <= 24 {
                let parts: Vec<String> = raw
                    .split('+')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .take(4)
                    .map(str::to_owned)
                    .collect();
                if !parts.is_empty() {
                    return parts;
                }
            }
            let clipped: String = raw.chars().take(18).collect();
            return vec![clipped];
        }
        if text_len > 0 {
            return vec!["•".repeat(text_len.clamp(1, 6))];
        }
        Vec::new()
    }

    fn removal_event(agent_id: String, hwnd: u64) -> SwarmCursorEvent {
        SwarmCursorEvent {
            agent_id,
            name: None,
            avatar: None,
            color: None,
            window_handle: Some(hwnd),
            space: SwarmCursorSpace::WindowNormalized,
            x: RESTING_PERCH_X,
            y: RESTING_PERCH_Y,
            highlight_rect: None,
            zone_rect: None,
            rubber_band_from: None,
            handoff_from: None,
            role: None,
            tool: SwarmCursorTool::Pointer,
            verb: None,
            detail: None,
            progress: None,
            progress_target: None,
            progress_duration_ms: None,
            path: Vec::new(),
            path_duration_ms: None,
            effect: SwarmCursorEffect::None,
            mood: None,
            crown: None,
            latch_anchor: None,
            look_at: None,
            radius: None,
            parent_id: None,
            signal: None,
            keys: Vec::new(),
            ttl_ms: None,
            remove: true,
        }
    }
}

impl OverlayRenderer for NativeOverlayRenderer {
    fn is_headless(&self) -> bool {
        false
    }

    fn on_snapshot(&self, snapshot: &DaemonSnapshot) {
        if let Ok(mut last) = self.last_snapshot.lock() {
            *last = Some(snapshot.clone());
        }
        if self.yielded_all.load(Ordering::Acquire) {
            return;
        }
        let yielded_set: HashSet<u64> = self
            .yielded_hwnds
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let Ok(mut overlays) = self.overlays.lock() else {
            return;
        };
        let Ok(mut active_by_hwnd) = self.active_agents_by_hwnd.lock() else {
            return;
        };

        // 1. Reap destroyed OS target windows immediately (preserving Desktop Stage `0`).
        let dead_hwnds: Vec<u64> = overlays
            .keys()
            .copied()
            .filter(|&hwnd| hwnd != DESKTOP_STAGE_HWND && !is_valid_target_window(hwnd))
            .collect();
        for hwnd in dead_hwnds {
            if let Some(mut handle) = overlays.remove(&hwnd) {
                handle.stop();
            }
            active_by_hwnd.remove(&hwnd);
        }

        let desired_by_hwnd =
            Self::plan_overlay_events_with_filter(snapshot, is_valid_target_window);

        // 2. Remove stale agents or clear windows that no longer host any active/focused companion.
        let prev_hwnds: Vec<u64> = active_by_hwnd.keys().copied().collect();
        for hwnd in prev_hwnds {
            if yielded_set.contains(&hwnd) {
                continue;
            }
            let Some(prev_ids) = active_by_hwnd.get(&hwnd) else {
                continue;
            };
            let desired_events = desired_by_hwnd.get(&hwnd);
            let desired_ids: HashSet<&str> = desired_events
                .map(|evs| evs.iter().map(|e| e.agent_id.as_str()).collect())
                .unwrap_or_default();

            if let Some(handle) = overlays.get(&hwnd) {
                if desired_ids.is_empty() {
                    handle.clear();
                } else {
                    for stale_id in prev_ids {
                        if !desired_ids.contains(stale_id.as_str()) {
                            let _ = handle.push_event(Self::removal_event(stale_id.clone(), hwnd));
                        }
                    }
                }
            }
            if desired_ids.is_empty() {
                active_by_hwnd.remove(&hwnd);
            }
        }

        // 3. Push desired companion events to their exact target HWND overlays.
        for (hwnd, events) in desired_by_hwnd {
            if yielded_set.contains(&hwnd) {
                continue;
            }
            let handle = match overlays.entry(hwnd) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let cfg = SwarmOverlayConfig {
                        target_window_handle: hwnd,
                        capture_visible: self.capture_visible,
                        export_frame_path: None,
                        initial_settings: SwarmOverlaySettings {
                            skin: Some(self.skin.clone()),
                            ..SwarmOverlaySettings::default()
                        },
                    };
                    let Ok(started) = SwarmOverlayHandle::start(cfg) else {
                        continue;
                    };
                    e.insert(started)
                }
            };
            let mut ids = HashSet::with_capacity(events.len());
            for ev in events {
                ids.insert(ev.agent_id.clone());
                let _ = handle.push_event(ev);
            }
            active_by_hwnd.insert(hwnd, ids);
        }
    }

    fn yield_overlay(&self, hwnd: Option<u64>, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut all_acked = true;
        let mut receivers = Vec::new();
        if let Ok(overlays) = self.overlays.lock() {
            match hwnd {
                Some(target) => {
                    if let Ok(mut yset) = self.yielded_hwnds.lock() {
                        yset.insert(target);
                    }
                    if let Some(handle) = overlays.get(&target) {
                        match handle.begin_yield() {
                            Some(rx) => receivers.push(rx),
                            None => all_acked = false,
                        }
                    }
                }
                None => {
                    self.yielded_all.store(true, Ordering::Release);
                    if let Ok(mut yset) = self.yielded_hwnds.lock() {
                        yset.extend(overlays.keys().copied());
                    }
                    receivers.reserve(overlays.len());
                    for handle in overlays.values() {
                        match handle.begin_yield() {
                            Some(rx) => receivers.push(rx),
                            None => all_acked = false,
                        }
                    }
                }
            }
        }
        let had_windows = !receivers.is_empty();
        for rx in receivers {
            let rem = deadline.saturating_duration_since(Instant::now());
            all_acked &= rx.recv_timeout(rem).unwrap_or(false);
        }
        #[cfg(windows)]
        if all_acked
            && had_windows
            && deadline.saturating_duration_since(Instant::now()) >= Duration::from_millis(20)
        {
            unsafe {
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
        }
        let _ = had_windows;
        all_acked
    }

    fn restore_overlay(&self) {
        self.yielded_all.store(false, Ordering::Release);
        let to_restore: HashSet<u64> = self
            .yielded_hwnds
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        if let Ok(overlays) = self.overlays.lock() {
            for hwnd in &to_restore {
                if let Some(handle) = overlays.get(hwnd) {
                    handle.restore();
                }
            }
        }
        let snap = self.last_snapshot.lock().ok().and_then(|g| g.clone());
        if let Some(mut s) = snap {
            s.yielded = false;
            self.on_snapshot(&s);
        }
    }
}

impl Drop for NativeOverlayRenderer {
    fn drop(&mut self) {
        if let Ok(mut overlays) = self.overlays.lock() {
            for (_, mut handle) in overlays.drain() {
                handle.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dcc_buddy_protocol::{BuddyRole, TargetRef};

    #[test]
    fn banner_avatar_poses_and_reduced_motion_match_spec() {
        let connecting = BannerAvatar::from_activity(BannerActivity::Connecting, true);
        let observing = BannerAvatar::from_activity(BannerActivity::Observing, true);
        assert_eq!(
            connecting.expression,
            AvatarExpression::WaitingForApplication
        );
        assert_eq!(observing.expression, AvatarExpression::Observing);
        assert_eq!(connecting.pose(220), [1, -2]);
        assert_eq!(observing.pose(450), [-2, 0]);
        assert_eq!(observing.pose(1600), [2, 0]);
        assert_eq!(
            BannerAvatar::from_activity(BannerActivity::Observing, false).pose(u64::MAX),
            [0, 0]
        );
    }

    #[test]
    fn migrated_skins_all_parse_cleanly() {
        let skins_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("skins");
        if !skins_dir.exists() {
            // Standalone `.crate` tarball outside workspace checkout
            return;
        }
        let entries: Vec<_> = std::fs::read_dir(&skins_dir)
            .expect("read assets/skins")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .collect();
        assert_eq!(entries.len(), 10, "expected 10 migrated skin packs");
        for entry in entries {
            let raw = std::fs::read_to_string(entry.path()).expect("read skin file");
            let spec = SwarmSkinSpec::from_json_str(&raw)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e}", entry.path().display()));
            assert!(!spec.id.is_empty());
        }
    }

    #[test]
    fn overlay_window_title_is_rebranded_to_dcc_buddy() {
        assert_eq!(swarm_cursors::OVERLAY_WINDOW_TITLE, "DCC Buddy Overlay");
    }

    #[test]
    fn native_renderer_translates_session_to_cursor_event() {
        let session = SessionSnapshot {
            session: "rig-1".into(),
            role: BuddyRole::Rig,
            parent: Some("lead".into()),
            label: "Rig Helper".into(),
            dcc_type: Some("maya".into()),
            status: BuddyStatus::Busy,
            detail: Some("Skinning".into()),
            progress: Some(0.5),
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: Some(TargetRef {
                hwnd: Some(1234),
                app: Some("maya".into()),
                ..Default::default()
            }),
            spawned_at_ms: 100,
            updated_at_ms: 120,
        };
        let ev = NativeOverlayRenderer::session_to_cursor_event(&session);
        assert_eq!(ev.agent_id, "rig-1");
        assert_eq!(ev.role.as_deref(), Some("rig"));
        assert_eq!(ev.color.as_deref(), Some(BuddyRole::Rig.spec().primary_hex));
        assert_eq!(ev.mood, Some(SwarmGoopMood::Work));
    }

    #[test]
    fn native_renderer_yield_and_restore_sync_ack_semantics() {
        let renderer = NativeOverlayRenderer::new(None);
        let snap = DaemonSnapshot {
            protocol_version: 2,
            seq: 1,
            timestamp_ms: 100,
            yielded: false,
            aggregate_status: BuddyStatus::Idle,
            active_focus: None,
            sessions: vec![SessionSnapshot {
                session: "s1".into(),
                role: BuddyRole::Lead,
                parent: None,
                label: "Lead".into(),
                dcc_type: None,
                status: BuddyStatus::Idle,
                detail: None,
                progress: None,
                orav_phase: None,
                orav_ok: None,
                active_interaction: None,
                target: None,
                spawned_at_ms: 100,
                updated_at_ms: 100,
            }],
            recent_events: vec![],
        };
        renderer.on_snapshot(&snap);
        assert!(renderer.yield_overlay(None, Duration::from_millis(25)));
        assert!(renderer.yielded_all.load(Ordering::Acquire));
        renderer.restore_overlay();
        assert!(!renderer.yielded_all.load(Ordering::Acquire));
    }

    #[cfg(windows)]
    #[test]
    fn windows_overlay_yield_sync_hides_window_and_restore_recovers() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, IsWindowVisible, RegisterClassW,
            SW_SHOWNOACTIVATE, ShowWindow, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use windows::core::PCWSTR;

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }

        let class_name: Vec<u16> = OsStr::new("DCC.Buddy.YieldTestTarget")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let title: Vec<u16> = OsStr::new("Target")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let target = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                40,
                40,
                320,
                240,
                None,
                None,
                Some(hinst.into()),
                None,
            )
        }
        .expect("create target test window");
        unsafe {
            let _ = ShowWindow(target, SW_SHOWNOACTIVATE);
        }

        let mut handle = SwarmOverlayHandle::start(SwarmOverlayConfig {
            target_window_handle: target.0 as usize as u64,
            capture_visible: false,
            export_frame_path: None,
            initial_settings: SwarmOverlaySettings::default(),
        })
        .expect("start overlay");

        let overlay_hwnd = HWND(handle.overlay_window_handle() as usize as *mut _);
        assert!(unsafe { IsWindowVisible(overlay_hwnd).as_bool() });

        let acked = handle.yield_sync(Duration::from_millis(250));
        assert!(acked, "yield_sync must hide overlay window and ACK");
        assert!(
            !unsafe { IsWindowVisible(overlay_hwnd).as_bool() },
            "overlay HWND must be hidden after yield_sync"
        );

        handle.restore();
        // Wait for the overlay thread wake/timer tick to re-show
        let restore_deadline = Instant::now() + Duration::from_millis(250);
        while !unsafe { IsWindowVisible(overlay_hwnd).as_bool() }
            && Instant::now() < restore_deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            unsafe { IsWindowVisible(overlay_hwnd).as_bool() },
            "overlay HWND must become visible again after restore"
        );

        handle.stop();
        unsafe {
            let _ = DestroyWindow(target);
        }
    }

    #[test]
    fn planner_consolidates_leads_switches_apps_cleanly_and_returns_to_resting_perch() {
        let maya_session = SessionSnapshot {
            session: "cua-maya".into(),
            role: BuddyRole::Lead,
            parent: None,
            label: "CUA: Maya".into(),
            dcc_type: Some("maya".into()),
            status: BuddyStatus::Idle,
            detail: None,
            progress: None,
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: Some(TargetRef {
                hwnd: Some(1001),
                app: Some("maya".into()),
                ..Default::default()
            }),
            spawned_at_ms: 100,
            updated_at_ms: 200,
        };
        let blender_session = SessionSnapshot {
            session: "cua-blender".into(),
            role: BuddyRole::Lead,
            parent: None,
            label: "CUA: Blender".into(),
            dcc_type: Some("blender".into()),
            status: BuddyStatus::Busy,
            detail: Some("Modeling".into()),
            progress: Some(0.5),
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: Some(TargetRef {
                hwnd: Some(2002),
                app: Some("blender".into()),
                ..Default::default()
            }),
            spawned_at_ms: 300,
            updated_at_ms: 400,
        };
        let idle_sub = SessionSnapshot {
            session: "rig-sub".into(),
            role: BuddyRole::Rig,
            parent: Some("cua-maya".into()),
            label: "Rig Sub".into(),
            dcc_type: Some("maya".into()),
            status: BuddyStatus::Idle,
            detail: None,
            progress: None,
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: Some(TargetRef {
                hwnd: Some(1001),
                ..Default::default()
            }),
            spawned_at_ms: 150,
            updated_at_ms: 250,
        };

        // 1. Active Blender (hwnd=2002) supersedes idle Maya (hwnd=1001) with zero duplicate Lead bodies
        let snap_active = DaemonSnapshot {
            protocol_version: 2,
            seq: 1,
            timestamp_ms: 400,
            yielded: false,
            aggregate_status: BuddyStatus::Busy,
            active_focus: None,
            sessions: vec![maya_session.clone(), blender_session.clone(), idle_sub],
            recent_events: vec![],
        };
        let planned =
            NativeOverlayRenderer::plan_overlay_events_with_filter(&snap_active, |h| h != 0);
        assert!(
            !planned.contains_key(&1001),
            "old Maya HWND must have zero duplicate/ghost cursors when Blender is active"
        );
        let bl_events = planned
            .get(&2002)
            .expect("Blender HWND has primary companion");
        assert_eq!(bl_events.len(), 1);
        assert_eq!(
            bl_events[0].agent_id,
            NativeOverlayRenderer::lead_agent_id_for_hwnd(2002)
        );
        assert_eq!(bl_events[0].mood, Some(SwarmGoopMood::Work));

        // 1b. When BOTH Maya (1001) and Blender (2002) have active Leads simultaneously,
        // BOTH windows render their own Lead companion in parallel, while duplicate Leads
        // targeting the same window coalesce into 1 Lead!
        let mut maya_active = maya_session.clone();
        maya_active.status = BuddyStatus::Busy;
        maya_active.detail = Some("Rigging".into());
        let mut blender_dup_lead = blender_session.clone();
        blender_dup_lead.session = "gateway-blender".into();
        let snap_parallel = DaemonSnapshot {
            protocol_version: 2,
            seq: 2,
            timestamp_ms: 420,
            yielded: false,
            aggregate_status: BuddyStatus::Busy,
            active_focus: None,
            sessions: vec![maya_active, blender_session.clone(), blender_dup_lead],
            recent_events: vec![],
        };
        let planned_parallel =
            NativeOverlayRenderer::plan_overlay_events_with_filter(&snap_parallel, |h| h != 0);
        assert_eq!(
            planned_parallel.len(),
            2,
            "both active DCC windows must render their Lead companions concurrently"
        );
        assert_eq!(
            planned_parallel.get(&1001).unwrap().len(),
            1,
            "Maya has 1 Lead"
        );
        assert_eq!(
            planned_parallel.get(&2002).unwrap().len(),
            1,
            "duplicate Leads on Blender coalesce into 1 Lead"
        );

        // 2. Once Blender finishes and decays to Idle, primary companion returns to resting perch ("原始状态")
        let mut blender_idle = blender_session;
        blender_idle.status = BuddyStatus::Idle;
        blender_idle.detail = None;
        blender_idle.progress = None;
        blender_idle.updated_at_ms = 500;
        let snap_idle = DaemonSnapshot {
            protocol_version: 2,
            seq: 3,
            timestamp_ms: 500,
            yielded: false,
            aggregate_status: BuddyStatus::Idle,
            active_focus: None,
            sessions: vec![maya_session, blender_idle],
            recent_events: vec![],
        };
        let planned_idle =
            NativeOverlayRenderer::plan_overlay_events_with_filter(&snap_idle, |h| h != 0);
        assert!(!planned_idle.contains_key(&1001));
        let resting = &planned_idle.get(&2002).unwrap()[0];
        assert_eq!(
            resting.agent_id,
            NativeOverlayRenderer::lead_agent_id_for_hwnd(2002)
        );
        assert_eq!(resting.mood, Some(SwarmGoopMood::Idle));
        assert_eq!(resting.detail, None);
        assert_eq!(resting.verb, None);
        assert_eq!(resting.highlight_rect, None);
        assert_eq!(resting.x, RESTING_PERCH_X);
        assert_eq!(resting.y, RESTING_PERCH_Y);
    }

    #[test]
    fn planner_supports_desktop_leader_dispatch_and_stationed_standby_agents() {
        use dcc_buddy_protocol::ScreenRect;

        // Stage 1: Master Leader arrives in screen center with zero window agents yet
        let master_lead = SessionSnapshot {
            session: "master-lead".into(),
            role: BuddyRole::Lead,
            parent: None,
            label: "Director".into(),
            dcc_type: None,
            status: BuddyStatus::Search,
            detail: Some("Planning OBS + Blender + Maya".into()),
            progress: Some(0.1),
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: None,
            spawned_at_ms: 100,
            updated_at_ms: 100,
        };
        let snap_center = DaemonSnapshot {
            protocol_version: 2,
            seq: 1,
            timestamp_ms: 150,
            yielded: false,
            aggregate_status: BuddyStatus::Search,
            active_focus: None,
            sessions: vec![master_lead.clone()],
            recent_events: vec![],
        };
        let p_center =
            NativeOverlayRenderer::plan_overlay_events_with_filter(&snap_center, |h| h != 0);
        let d_evs = p_center
            .get(&DESKTOP_STAGE_HWND)
            .expect("desktop stage active");
        assert_eq!(d_evs.len(), 1);
        assert_eq!(d_evs[0].x, DESKTOP_CENTER_STAGE_X);
        assert_eq!(d_evs[0].y, DESKTOP_CENTER_STAGE_Y);
        assert_eq!(d_evs[0].crown, Some(SwarmGoopCrown::Spark));

        // Stage 2: Dispatches OBS Agent (Idle standby on OBS=3003), Blender Agent (Busy on 2002),
        // and Maya Agent (Idle standby on 1001). Master Leader glides to top-center perch!
        let obs_standby = SessionSnapshot {
            session: "obs-agent".into(),
            role: BuddyRole::Lookdev,
            parent: Some("master-lead".into()),
            label: "OBS Recorder".into(),
            dcc_type: Some("obs".into()),
            status: BuddyStatus::Idle,
            detail: Some("REC 待命中".into()),
            progress: None,
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: Some(TargetRef {
                hwnd: Some(3003),
                rect: Some(ScreenRect {
                    x: 900.0,
                    y: 1400.0,
                    width: 1200.0,
                    height: 500.0,
                }),
                ..Default::default()
            }),
            spawned_at_ms: 400,
            updated_at_ms: 450,
        };
        let blender_busy = SessionSnapshot {
            session: "blender-agent".into(),
            role: BuddyRole::Model,
            parent: Some("master-lead".into()),
            label: "Blender Sculptor".into(),
            dcc_type: Some("blender".into()),
            status: BuddyStatus::Busy,
            detail: Some("Modeling Cyber-Core".into()),
            progress: Some(0.5),
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: Some(TargetRef {
                hwnd: Some(2002),
                ..Default::default()
            }),
            spawned_at_ms: 500,
            updated_at_ms: 600,
        };
        let maya_standby = SessionSnapshot {
            session: "maya-agent".into(),
            role: BuddyRole::Rig,
            parent: Some("master-lead".into()),
            label: "Maya Rigger".into(),
            dcc_type: Some("maya".into()),
            status: BuddyStatus::Idle,
            detail: Some("待命接收资产".into()),
            progress: None,
            orav_phase: None,
            orav_ok: None,
            active_interaction: None,
            target: Some(TargetRef {
                hwnd: Some(1001),
                ..Default::default()
            }),
            spawned_at_ms: 550,
            updated_at_ms: 600,
        };
        let snap_multi = DaemonSnapshot {
            protocol_version: 2,
            seq: 2,
            timestamp_ms: 700,
            yielded: false,
            aggregate_status: BuddyStatus::Busy,
            active_focus: None,
            sessions: vec![master_lead, obs_standby, blender_busy, maya_standby],
            recent_events: vec![],
        };
        let p_multi =
            NativeOverlayRenderer::plan_overlay_events_with_filter(&snap_multi, |h| h != 0);
        // Desktop Master Leader glided up to top-center conductor bridge + emitted split-out traveler!
        let d_multi = p_multi.get(&DESKTOP_STAGE_HWND).expect("desktop conductor");
        assert_eq!(d_multi[0].y, DESKTOP_CONDUCTOR_PERCH_Y);
        assert!(
            d_multi
                .iter()
                .any(|e| e.agent_id == "dispatch-travel-obs-agent"),
            "freshly spawned child emits split-out dispatch traveler on Desktop Stage"
        );
        // While its split-out droplet is still in flight (<560ms old), the OBS child is
        // carried by the desktop traveler only, so exactly one body crosses the screen.
        assert!(
            !p_multi.contains_key(&3003),
            "in-flight child must not also appear in its target window"
        );
        // Once landed, every app shows its own stationed agent.
        let mut snap_landed = snap_multi.clone();
        snap_landed.timestamp_ms = 1_200;
        let p_multi =
            NativeOverlayRenderer::plan_overlay_events_with_filter(&snap_landed, |h| h != 0);
        let obs_ev = &p_multi.get(&3003).expect("OBS stationed agent")[0];
        assert_eq!(obs_ev.name.as_deref(), Some("OBS Recorder"));
        assert_eq!(obs_ev.mood, Some(SwarmGoopMood::Idle));
        assert_eq!(obs_ev.detail.as_deref(), Some("REC 待命中"));
        assert!(obs_ev.handoff_from.is_some());
        assert!(
            obs_ev.x.is_nan() && obs_ev.y == 0.0,
            "stationed agent holds its landing spot instead of parking in the header"
        );
        assert_eq!(
            p_multi.get(&2002).expect("Blender active agent")[0].mood,
            Some(SwarmGoopMood::Work)
        );
        assert_eq!(
            p_multi.get(&1001).expect("Maya standby agent")[0]
                .name
                .as_deref(),
            Some("Maya Rigger")
        );
    }

    #[test]
    fn planner_keeps_parent_primary_on_same_window_and_maps_mixed_interactions() {
        use dcc_buddy_protocol::{
            InteractionKind, InteractionPhase, InteractionState, ScreenPoint, ScreenRect,
        };
        let blender_hwnd = 2002u64;
        let maya_hwnd = 1001u64;
        let mk = |session: &str,
                  role: BuddyRole,
                  parent: Option<&str>,
                  label: &str,
                  status: BuddyStatus,
                  hwnd: u64,
                  spawned_at_ms: u64,
                  updated_at_ms: u64,
                  inter: Option<InteractionState>| SessionSnapshot {
            session: session.into(),
            role,
            parent: parent.map(str::to_owned),
            label: label.into(),
            dcc_type: Some("blender".into()),
            status,
            detail: Some(label.into()),
            progress: Some(0.5),
            target: Some(TargetRef {
                pid: Some(100),
                hwnd: Some(hwnd),
                app: None,
                rect: Some(ScreenRect {
                    x: 120.0,
                    y: 200.0,
                    width: 140.0,
                    height: 80.0,
                }),
                element_ref: None,
                label: None,
            }),
            orav_phase: None,
            orav_ok: None,
            active_interaction: inter,
            spawned_at_ms,
            updated_at_ms,
        };

        let snapshot = DaemonSnapshot {
            protocol_version: 2,
            seq: 99,
            timestamp_ms: 5000,
            yielded: false,
            aggregate_status: BuddyStatus::Busy,
            active_focus: None,
            sessions: vec![
                // Blender parent (older updated_at) + local LookDev child (newer updated_at + Type interaction!)
                mk(
                    "blender-agent",
                    BuddyRole::Model,
                    Some("director"),
                    "Blender Agent",
                    BuddyStatus::Busy,
                    blender_hwnd,
                    1000,
                    2000,
                    None,
                ),
                mk(
                    "bl-lookdev",
                    BuddyRole::Lookdev,
                    Some("blender-agent"),
                    "LookDev",
                    BuddyStatus::Busy,
                    blender_hwnd,
                    3000,
                    4900,
                    Some(InteractionState {
                        kind: InteractionKind::Type { text_len: 6 },
                        target: TargetRef {
                            hwnd: Some(blender_hwnd),
                            rect: Some(ScreenRect {
                                x: 700.0,
                                y: 300.0,
                                width: 160.0,
                                height: 28.0,
                            }),
                            label: Some("Ctrl+S".into()),
                            ..Default::default()
                        },
                        phase: InteractionPhase::Begin,
                        started_at_ms: 4800,
                        updated_at_ms: 4900,
                    }),
                ),
                // Maya parent (Drag) + Animator child (Scrub) running concurrently!
                mk(
                    "maya-agent",
                    BuddyRole::Rig,
                    Some("director"),
                    "Maya Agent",
                    BuddyStatus::Busy,
                    maya_hwnd,
                    1100,
                    2200,
                    Some(InteractionState {
                        kind: InteractionKind::Drag {
                            from: ScreenPoint {
                                x: 1400.0,
                                y: 500.0,
                            },
                            to: ScreenPoint {
                                x: 1600.0,
                                y: 480.0,
                            },
                        },
                        target: TargetRef {
                            hwnd: Some(maya_hwnd),
                            ..Default::default()
                        },
                        phase: InteractionPhase::Update,
                        started_at_ms: 2100,
                        updated_at_ms: 2200,
                    }),
                ),
                mk(
                    "maya-anim",
                    BuddyRole::Anim,
                    Some("maya-agent"),
                    "Animator",
                    BuddyStatus::Busy,
                    maya_hwnd,
                    3500,
                    4950,
                    Some(InteractionState {
                        kind: InteractionKind::Scrub { value: 0.65 },
                        target: TargetRef {
                            hwnd: Some(maya_hwnd),
                            rect: Some(ScreenRect {
                                x: 1200.0,
                                y: 920.0,
                                width: 320.0,
                                height: 28.0,
                            }),
                            label: Some("Frame 30".into()),
                            ..Default::default()
                        },
                        phase: InteractionPhase::Update,
                        started_at_ms: 4900,
                        updated_at_ms: 4950,
                    }),
                ),
            ],
            recent_events: Vec::new(),
        };

        let planned = NativeOverlayRenderer::plan_overlay_events_with_filter(&snapshot, |_| true);
        let bl = planned.get(&blender_hwnd).expect("blender events");
        assert_eq!(bl.len(), 2, "parent + 1 child on Blender");
        assert_eq!(
            bl[0].name.as_deref(),
            Some("Blender Agent"),
            "local child must never steal primary slot from parent on same window"
        );
        assert_eq!(bl[1].name.as_deref(), Some("LookDev"));
        assert_eq!(bl[1].keys, vec!["Ctrl", "S"]);
        assert!(bl[1].highlight_rect.is_some());
        assert!(bl[1].look_at.is_some());

        let ma = planned.get(&maya_hwnd).expect("maya events");
        assert_eq!(ma.len(), 2, "parent + 1 child on Maya");
        assert_eq!(ma[0].name.as_deref(), Some("Maya Agent"));
        assert!(ma[0].rubber_band_from.is_some());
        assert_eq!(ma[1].name.as_deref(), Some("Animator"));
        assert_eq!(ma[1].tool, SwarmCursorTool::RigAxis);
        assert!(ma[1].highlight_rect.is_some());
    }

    #[cfg(windows)]
    #[test]
    fn windows_overlay_tracks_target_z_order_behind_foreground_window() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDPREV, GWL_EXSTYLE, GetWindow,
            GetWindowLongW, HWND_TOP, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow, WNDCLASSW, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP,
        };
        use windows::core::PCWSTR;

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }

        let class_name: Vec<u16> = OsStr::new("DCC.Buddy.ZOrderTest")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let title_a: Vec<u16> = OsStr::new("TargetA").encode_wide().chain(Some(0)).collect();
        let title_b: Vec<u16> = OsStr::new("BlockerB")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let target_a = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_a.as_ptr()),
                WS_POPUP,
                50,
                50,
                300,
                220,
                None,
                None,
                Some(hinst.into()),
                None,
            )
        }
        .expect("create target_a");
        let blocker_b = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_b.as_ptr()),
                WS_POPUP,
                50,
                50,
                300,
                220,
                None,
                None,
                Some(hinst.into()),
                None,
            )
        }
        .expect("create blocker_b");
        unsafe {
            let _ = ShowWindow(target_a, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(blocker_b, SW_SHOWNOACTIVATE);
        }

        let mut handle = SwarmOverlayHandle::start(SwarmOverlayConfig {
            target_window_handle: target_a.0 as usize as u64,
            capture_visible: false,
            export_frame_path: None,
            initial_settings: SwarmOverlaySettings::default(),
        })
        .expect("start overlay on target_a");
        let overlay_hwnd = HWND(handle.overlay_window_handle() as usize as *mut _);

        // Non-topmost target must NOT produce a WS_EX_TOPMOST overlay!
        let ex = unsafe { GetWindowLongW(overlay_hwnd, GWL_EXSTYLE) } as u32;
        assert_eq!(
            ex & WS_EX_TOPMOST.0,
            0,
            "overlay attached to normal DCC window must not force WS_EX_TOPMOST"
        );

        // Raise blocker_b to front (simulating user clicking/moving another window in front of target_a)
        unsafe {
            let _ = SetWindowPos(
                blocker_b,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        // Push an active event and let the overlay tick once
        let _ = handle.push_event(SwarmCursorEvent {
            agent_id: "voxy-primary".into(),
            name: Some("Voxy".into()),
            avatar: None,
            color: None,
            window_handle: Some(target_a.0 as usize as u64),
            space: SwarmCursorSpace::WindowNormalized,
            x: 0.5,
            y: 0.5,
            highlight_rect: None,
            zone_rect: None,
            rubber_band_from: None,
            handoff_from: None,
            role: Some("lead".into()),
            tool: SwarmCursorTool::Pointer,
            verb: Some("busy".into()),
            detail: None,
            progress: None,
            progress_target: None,
            progress_duration_ms: None,
            path: Vec::new(),
            path_duration_ms: None,
            effect: SwarmCursorEffect::None,
            mood: Some(SwarmGoopMood::Work),
            crown: None,
            latch_anchor: None,
            look_at: None,
            radius: Some(28.0),
            parent_id: None,
            signal: None,
            keys: Vec::new(),
            ttl_ms: None,
            remove: false,
        });
        std::thread::sleep(Duration::from_millis(60));

        // Walk upward (GW_HWNDPREV) from target_a: we must encounter overlay_hwnd BEFORE blocker_b!
        let mut cur = target_a;
        let mut saw_overlay = false;
        let mut saw_blocker_after_overlay = false;
        for _ in 0..256 {
            let Ok(prev) = (unsafe { GetWindow(cur, GW_HWNDPREV) }) else {
                break;
            };
            if prev.0.is_null() {
                break;
            }
            if prev == overlay_hwnd {
                saw_overlay = true;
            } else if prev == blocker_b {
                assert!(
                    saw_overlay,
                    "blocker_b came BEFORE overlay_hwnd upward from target_a — meaning overlay_hwnd floated above blocker_b!"
                );
                saw_blocker_after_overlay = true;
                break;
            }
            cur = prev;
        }
        assert!(saw_overlay, "overlay_hwnd must sit above target_a");
        assert!(
            saw_blocker_after_overlay,
            "blocker_b must sit strictly above overlay_hwnd so foreground windows occlude Buddy"
        );

        handle.stop();
        unsafe {
            let _ = DestroyWindow(blocker_b);
            let _ = DestroyWindow(target_a);
        }
    }
}
