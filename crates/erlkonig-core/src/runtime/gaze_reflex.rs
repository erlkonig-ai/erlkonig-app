//! Operator-configured in-process Nano gaze reflex organ sharing the owner's
//! single `SharedPile` handle (`faculties::body::Body::intent()`) and live
//! embedded Nano weights (`GazeProber`, zero extra weight VRAM, zero resident
//! slots, zero KV cache).

use std::any::Any;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use faculties::body::{Body, IntentObservation};
use faculties::storage::{NodeId, Storage};
use serde::{Deserialize, Serialize};
use triblespace::prelude::Id;

use crate::status::Status;

const UNIX_TO_TAI_NS: i128 = 2_208_988_837_000_000_000;
const PIXTRAL_TILE_PX: usize = 28;

pub type Pose = [[f64; 4]; 4];

/// Request handed to a stateless in-process [`GazeProber`].
pub struct GazeProbeRequest {
    pub jpeg_bytes: Vec<u8>,
    pub cue: String,
    pub attn_width: usize,
    pub attn_height: usize,
    pub max_slot: usize,
    pub attn_min_mass: Option<f32>,
    pub attn_min_box3: Option<f32>,
    pub attn_min_top9: Option<f32>,
    pub presence_min_mass: Option<f32>,
    pub novelty_max_cos: Option<f32>,
    pub anchor: Option<Arc<dyn Any + Send + Sync>>,
    pub timeout: Duration,
}

/// Outcome returned by a stateless in-process [`GazeProber`].
pub enum GazeProbeResult {
    /// Embedded model weights are not bound yet (non-fatal; caller waits).
    Unbound,
    /// Exposure-invariant ViT novelty gate skipped the LLM pass on a static frame.
    NoveltyHold { max_cos_dist: f32 },
    /// Early-layer MQA gaze localization ran cleanly.
    Evaluated {
        u: f32,
        v: f32,
        loc_img_mass: f32,
        loc_box3_mass: f32,
        loc_top9_mass: f32,
        presence_img_mass: Option<f32>,
        should_hold: bool,
        anchor: Arc<dyn Any + Send + Sync>,
    },
}

/// Backend-agnostic stateless gaze prober shared with an embedded resident model.
pub trait GazeProber: Send + Sync {
    fn probe(&self, req: GazeProbeRequest) -> Result<GazeProbeResult>;
}

fn default_attn_width() -> usize { 392 }
fn default_attn_height() -> usize { 224 }
fn default_max_slot() -> usize { 30 }
fn default_attn_min_top9() -> Option<f32> { Some(0.36) }
fn default_novelty_max_cos() -> Option<f32> { Some(0.25) }
fn default_novelty_settle_deg() -> f64 { 4.0 }
fn default_novelty_max_hold_ticks() -> u32 { 10 }
fn default_hz() -> f64 { 5.0 }
fn default_kp() -> f64 { 0.7 }
fn default_max_step_deg() -> f64 { 15.0 }
fn default_yaw_limit_deg() -> f64 { 35.0 }
fn default_pitch_limit_deg() -> f64 { 20.0 }
fn default_pitch_up_limit_deg() -> f64 { 12.0 }
fn default_horizontal_fov() -> f64 { 75.0 }
fn default_vertical_fov() -> f64 { 46.0 }
fn default_max_frame_age_ms() -> u64 { 500 }
fn default_pose_pair_max_skew_ms() -> u64 { 100 }
fn default_intent_ttl_s() -> f64 { 600.0 }
fn default_probe_timeout_ms() -> u64 { 2_000 }
fn default_reconnect_backoff_ms() -> u64 { 500 }
fn default_feed_forward_lead_s() -> f64 { 0.0 }
fn default_feed_forward_max_speed_deg_s() -> f64 { 60.0 }
fn default_feed_forward_jump_reset_deg() -> f64 { 25.0 }

/// Operator-supplied configuration for `--gaze-reflex-config <ABSOLUTE_JSON_PATH>`.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GazeReflexConfig {
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) prober_override: Option<Arc<dyn GazeProber>>,
    pub workspace: String,
    pub soma_url: String,
    /// Static override cue for mock/offline testing only. When `Some`, this takes
    /// precedence over `Body::intent()` so dynamic `rest` commands written to the pile
    /// CANNOT override it (`Astra 37290acc`). Leave `None` for any live physical run.
    #[serde(default)]
    pub fixed_intent: Option<String>,
    #[serde(default = "default_attn_width")]
    pub attn_width: usize,
    #[serde(default = "default_attn_height")]
    pub attn_height: usize,
    #[serde(default = "default_max_slot")]
    pub max_slot: usize,
    #[serde(default)]
    pub attn_min_mass: Option<f32>,
    #[serde(default)]
    pub attn_min_box3: Option<f32>,
    #[serde(default = "default_attn_min_top9")]
    pub attn_min_top9: Option<f32>,
    #[serde(default)]
    pub presence_min_mass: Option<f32>,
    #[serde(default = "default_novelty_max_cos")]
    pub novelty_max_cos: Option<f32>,
    #[serde(default = "default_novelty_settle_deg")]
    pub novelty_settle_deg: f64,
    #[serde(default = "default_novelty_max_hold_ticks")]
    pub novelty_max_hold_ticks: u32,
    #[serde(default = "default_hz")]
    pub hz: f64,
    #[serde(default = "default_kp")]
    pub kp: f64,
    #[serde(default = "default_max_step_deg")]
    pub max_step_deg: f64,
    #[serde(default = "default_yaw_limit_deg")]
    pub yaw_limit_deg: f64,
    #[serde(default = "default_pitch_limit_deg")]
    pub pitch_limit_deg: f64,
    #[serde(default = "default_pitch_up_limit_deg")]
    pub pitch_up_limit_deg: f64,
    #[serde(default = "default_horizontal_fov")]
    pub horizontal_fov: f64,
    #[serde(default = "default_vertical_fov")]
    pub vertical_fov: f64,
    #[serde(default)]
    pub ignore_calibration: bool,
    #[serde(default = "default_max_frame_age_ms")]
    pub max_frame_age_ms: u64,
    #[serde(default = "default_pose_pair_max_skew_ms")]
    pub pose_pair_max_skew_ms: u64,
    #[serde(default = "default_intent_ttl_s")]
    pub intent_ttl_s: f64,
    #[serde(default = "default_probe_timeout_ms")]
    pub probe_timeout_ms: u64,
    #[serde(default = "default_reconnect_backoff_ms")]
    pub reconnect_backoff_ms: u64,
    #[serde(default)]
    pub dry_run: bool,
    /// Optional 3-point world-frame angular velocity feed-forward lead time in seconds
    /// (`0.0` disables feed-forward; recommended `~1.5 / hz`, e.g. `0.30` at `5 Hz`, per `71416bc7`).
    #[serde(default = "default_feed_forward_lead_s")]
    pub feed_forward_lead_s: f64,
    /// Speed cap (`deg/s`) on each axis of the 3-point velocity estimate (`default 60.0`).
    #[serde(default = "default_feed_forward_max_speed_deg_s")]
    pub feed_forward_max_speed_deg_s: f64,
    /// Single-tick target angle jump (`deg`) that resets velocity history so step jumps
    /// never overshoot (`default 25.0`).
    #[serde(default = "default_feed_forward_jump_reset_deg")]
    pub feed_forward_jump_reset_deg: f64,
}

impl std::fmt::Debug for GazeReflexConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GazeReflexConfig")
            .field("workspace", &self.workspace)
            .field("soma_url", &self.soma_url)
            .field("attn_width", &self.attn_width)
            .field("attn_height", &self.attn_height)
            .field("max_slot", &self.max_slot)
            .field("dry_run", &self.dry_run)
            .finish()
    }
}

impl GazeReflexConfig {
    pub fn from_json_file(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "gaze-reflex config path must be absolute"
        );
        let cfg: Self = serde_json::from_slice(
            &std::fs::read(path)
                .with_context(|| format!("read gaze-reflex config {}", path.display()))?,
        )
        .with_context(|| format!("parse gaze-reflex config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.workspace.trim().is_empty(),
            "gaze-reflex workspace required"
        );
        let url = reqwest::Url::parse(self.soma_url.trim())
            .with_context(|| format!("invalid gaze-reflex soma_url {:?}", self.soma_url))?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "gaze-reflex soma_url must use http or https"
        );
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "gaze-reflex soma_url must not carry userinfo"
        );
        ensure!(url.host_str().is_some(), "gaze-reflex soma_url needs a host");
        ensure!(
            self.attn_width >= PIXTRAL_TILE_PX
                && self.attn_height >= PIXTRAL_TILE_PX
                && self.attn_width <= 1540
                && self.attn_height <= 1540
                && self.attn_width % PIXTRAL_TILE_PX == 0
                && self.attn_height % PIXTRAL_TILE_PX == 0,
            "gaze-reflex attn dimensions {}x{} must be multiples of {PIXTRAL_TILE_PX} in 28..=1540",
            self.attn_width,
            self.attn_height
        );
        ensure!(
            self.max_slot >= 21,
            "gaze-reflex max_slot must be >= 21 (got {})",
            self.max_slot
        );
        for (name, opt) in [
            ("attn_min_mass", self.attn_min_mass),
            ("attn_min_box3", self.attn_min_box3),
            ("attn_min_top9", self.attn_min_top9),
            ("presence_min_mass", self.presence_min_mass),
        ] {
            if let Some(v) = opt {
                ensure!(
                    v.is_finite() && (0.0..=1.0).contains(&v),
                    "gaze-reflex {name} ({v}) must be finite in [0.0, 1.0]"
                );
            }
        }
        if let Some(v) = self.novelty_max_cos {
            ensure!(
                v.is_finite() && (0.0..=2.0).contains(&v),
                "gaze-reflex novelty_max_cos ({v}) must be finite in [0.0, 2.0]"
            );
        }
        ensure!(
            self.novelty_settle_deg.is_finite()
                && (0.0..90.0).contains(&self.novelty_settle_deg),
            "gaze-reflex novelty_settle_deg out of range"
        );
        ensure!(
            self.hz.is_finite() && self.hz > 0.0 && self.hz <= 60.0,
            "gaze-reflex hz must be finite in (0, 60]"
        );
        ensure!(
            self.kp.is_finite() && self.kp > 0.0 && self.kp <= 2.0,
            "gaze-reflex kp must be finite in (0, 2]"
        );
        ensure!(
            self.max_step_deg.is_finite() && self.max_step_deg > 0.0 && self.max_step_deg <= 90.0,
            "gaze-reflex max_step_deg out of range"
        );
        ensure!(
            self.yaw_limit_deg.is_finite() && (0.0..=90.0).contains(&self.yaw_limit_deg)
                && self.pitch_limit_deg.is_finite() && (0.0..=45.0).contains(&self.pitch_limit_deg)
                && self.pitch_up_limit_deg.is_finite() && (0.0..=45.0).contains(&self.pitch_up_limit_deg),
            "gaze-reflex yaw/pitch limits out of range"
        );
        ensure!(
            self.horizontal_fov.is_finite() && (1.0..180.0).contains(&self.horizontal_fov)
                && self.vertical_fov.is_finite() && (1.0..180.0).contains(&self.vertical_fov),
            "gaze-reflex FOV out of range"
        );
        ensure!(
            self.max_frame_age_ms > 0 && self.pose_pair_max_skew_ms > 0 && self.probe_timeout_ms > 0,
            "gaze-reflex timeouts and age bounds must be > 0"
        );
        ensure!(
            self.intent_ttl_s.is_finite() && self.intent_ttl_s > 0.0,
            "gaze-reflex intent_ttl_s must be finite and > 0"
        );
        ensure!(
            self.feed_forward_lead_s.is_finite() && (0.0..=1.0).contains(&self.feed_forward_lead_s),
            "gaze-reflex feed_forward_lead_s must be finite in [0.0, 1.0]"
        );
        ensure!(
            self.feed_forward_max_speed_deg_s.is_finite()
                && self.feed_forward_max_speed_deg_s > 0.0
                && self.feed_forward_max_speed_deg_s <= 360.0,
            "gaze-reflex feed_forward_max_speed_deg_s must be finite in (0, 360]"
        );
        ensure!(
            self.feed_forward_jump_reset_deg.is_finite()
                && self.feed_forward_jump_reset_deg > 0.0
                && self.feed_forward_jump_reset_deg <= 180.0,
            "gaze-reflex feed_forward_jump_reset_deg must be finite in (0, 180]"
        );
        ensure!(
            self.reconnect_backoff_ms > 0,
            "gaze-reflex reconnect_backoff_ms must be > 0"
        );
        Ok(())
    }
}

pub(crate) struct GazeReflexSession {
    storage: Storage,
}

pub(crate) fn prepare_session(
    config: &GazeReflexConfig,
    node: &super::SharedNode,
    storage: &Storage,
    signer: NodeId,
) -> Result<GazeReflexSession> {
    config.validate()?;
    let workspace = super::with_node(node, |n| n.config()?.select_workspace(&config.workspace))?;
    Ok(GazeReflexSession {
        storage: storage.clone().with_workspace(workspace, signer),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FrameStamp {
    epoch: u64,
    seq: u64,
    capture_unix_ns: i64,
    capture_mono_ns: u64,
}

fn parse_frame_header(raw: &str) -> Result<FrameStamp> {
    let mut parts = raw.trim().split(',');
    let epoch: u64 = parts
        .next()
        .context("missing epoch")?
        .trim()
        .parse()
        .context("parse epoch")?;
    let seq: u64 = parts
        .next()
        .context("missing seq")?
        .trim()
        .parse()
        .context("parse seq")?;
    let capture_unix_ns: i64 = parts
        .next()
        .context("missing capture_unix_ns")?
        .trim()
        .parse()
        .context("parse capture_unix_ns")?;
    let capture_mono_ns: u64 = parts
        .next()
        .context("missing capture_mono_ns")?
        .trim()
        .parse()
        .context("parse capture_mono_ns")?;
    ensure!(parts.next().is_none(), "extra fields in x-soma-camera-frame");
    Ok(FrameStamp {
        epoch,
        seq,
        capture_unix_ns,
        capture_mono_ns,
    })
}

#[derive(Clone, Deserialize)]
struct SomaState {
    head_pose: Pose,
    joints: SomaJoints,
    torque: bool,
}

#[derive(Clone, Deserialize)]
struct SomaJoints {
    t: f64,
    body_yaw: f64,
    antennas: [f64; 2],
}

#[derive(Clone, Deserialize)]
struct SomaCalibration {
    size: [u32; 2],
    fx: f64,
    fy: f64,
    cx: f64,
    cy: f64,
    #[serde(default)]
    distortion: Vec<f64>,
}

enum Lens {
    Calibrated(SomaCalibration),
    Linear([f64; 2]),
}

impl Lens {
    fn head_ray(&self, u: f32, v: f32) -> Result<[f64; 3]> {
        ensure!(u.is_finite() && v.is_finite(), "nonfinite gaze (u, v)");
        let u = (u as f64).clamp(0.0, 1.0);
        let v = (v as f64).clamp(0.0, 1.0);
        match self {
            Lens::Linear([hfov, vfov]) => {
                let x = (u - 0.5) * 2.0 * (hfov * 0.5).tan();
                let y = (v - 0.5) * 2.0 * (vfov * 0.5).tan();
                Ok([1.0, -x, -y])
            }
            Lens::Calibrated(cal) => {
                ensure!(
                    cal.size[0] > 0 && cal.size[1] > 0 && cal.fx > 0.0 && cal.fy > 0.0,
                    "invalid Soma camera calibration"
                );
                let px = u * cal.size[0] as f64 - 0.5;
                let py = v * cal.size[1] as f64 - 0.5;
                let xd = (px - cal.cx) / cal.fx;
                let yd = (py - cal.cy) / cal.fy;
                // Undistort rational Brown-Conrady via 8 fixed-point iterations (0 distortion -> exact).
                let k1 = cal.distortion.first().copied().unwrap_or(0.0);
                let k2 = cal.distortion.get(1).copied().unwrap_or(0.0);
                let p1 = cal.distortion.get(2).copied().unwrap_or(0.0);
                let p2 = cal.distortion.get(3).copied().unwrap_or(0.0);
                let k3 = cal.distortion.get(4).copied().unwrap_or(0.0);
                let mut x = xd;
                let mut y = yd;
                for _ in 0..8 {
                    let r2 = x * x + y * y;
                    let radial = 1.0 + k1 * r2 + k2 * r2 * r2 + k3 * r2 * r2 * r2;
                    if !radial.is_finite() || radial.abs() < 1e-6 {
                        break;
                    }
                    let tx = 2.0 * p1 * x * y + p2 * (r2 + 2.0 * x * x);
                    let ty = p1 * (r2 + 2.0 * y * y) + 2.0 * p2 * x * y;
                    x = (xd - tx) / radial;
                    y = (yd - ty) / radial;
                }
                Ok([1.0, -x, -y])
            }
        }
    }
}

fn pose_to_rpy(pose: &Pose) -> [f64; 3] {
    let pitch = (-pose[2][0]).clamp(-1.0, 1.0).asin();
    let yaw = pose[1][0].atan2(pose[0][0]);
    let roll = pose[2][1].atan2(pose[2][2]);
    [roll, pitch, yaw]
}

fn orient(mut pose: Pose, angles_yaw_pitch: [f64; 2]) -> Pose {
    let (sy, cy) = angles_yaw_pitch[0].sin_cos();
    let (sp, cp) = angles_yaw_pitch[1].sin_cos();
    let rotation = [
        [cy * cp, -sy, cy * sp],
        [sy * cp, cy, sy * sp],
        [-sp, 0.0, cp],
    ];
    for r in 0..3 {
        pose[r][..3].copy_from_slice(&rotation[r]);
    }
    pose
}

fn ray_to_head_delta(ray: [f64; 3]) -> Result<(f64, f64)> {
    ensure!(
        ray.iter().all(|v| v.is_finite()) && ray[0] > 0.0,
        "invalid head ray {ray:?}"
    );
    let dyaw = ray[1].atan2(ray[0]);
    let dpitch = (-ray[2]).atan2(ray[0].hypot(ray[1]));
    Ok((dpitch, dyaw))
}

/// Rotate a head-frame ray by the capture pose's 3x3 rotation matrix into world
/// coordinates and return `(world_yaw_rad, world_pitch_rad)` without any positive-x
/// assumption (fixing mixed-axis Euler drift, Astra `be8e4dab` & Pisib `c772a232`).
fn world_ray_bearings(capture_pose: &Pose, head_ray: [f64; 3]) -> Result<(f64, f64)> {
    ensure!(
        head_ray.iter().all(|v| v.is_finite())
            && capture_pose.iter().flatten().all(|v| v.is_finite()),
        "nonfinite pose or head ray"
    );
    let wx = capture_pose[0][0] * head_ray[0]
        + capture_pose[0][1] * head_ray[1]
        + capture_pose[0][2] * head_ray[2];
    let wy = capture_pose[1][0] * head_ray[0]
        + capture_pose[1][1] * head_ray[1]
        + capture_pose[1][2] * head_ray[2];
    let wz = capture_pose[2][0] * head_ray[0]
        + capture_pose[2][1] * head_ray[1]
        + capture_pose[2][2] * head_ray[2];
    let norm = (wx * wx + wy * wy + wz * wz).sqrt();
    ensure!(norm.is_finite() && norm > 1e-12, "degenerate world ray");
    let world_yaw = wy.atan2(wx);
    let world_pitch = (-wz).atan2(wx.hypot(wy));
    Ok((world_yaw, world_pitch))
}

fn wrap_pi(mut angle: f64) -> f64 {
    while angle > std::f64::consts::PI {
        angle -= std::f64::consts::TAU;
    }
    while angle < -std::f64::consts::PI {
        angle += std::f64::consts::TAU;
    }
    angle
}

#[allow(clippy::too_many_arguments)]
fn apply_delta_clamped(
    current_pose: Pose,
    dpitch_rad: f64,
    dyaw_rad: f64,
    ff_pitch_rad: f64,
    ff_yaw_rad: f64,
    kp: f64,
    max_step_rad: f64,
    yaw_limit_rad: f64,
    pitch_up_limit_rad: f64,
    pitch_down_limit_rad: f64,
) -> Result<([f64; 2], Pose)> {
    ensure!(
        dpitch_rad.is_finite()
            && dyaw_rad.is_finite()
            && ff_pitch_rad.is_finite()
            && ff_yaw_rad.is_finite(),
        "nonfinite delta"
    );
    let [_roll, cur_pitch, cur_yaw] = pose_to_rpy(&current_pose);
    ensure!(cur_pitch.is_finite() && cur_yaw.is_finite(), "nonfinite pose");
    let step_pitch = (kp * dpitch_rad + ff_pitch_rad).clamp(-max_step_rad, max_step_rad);
    let step_yaw = (kp * dyaw_rad + ff_yaw_rad).clamp(-max_step_rad, max_step_rad);
    let target_yaw = (cur_yaw + step_yaw).clamp(-yaw_limit_rad, yaw_limit_rad);
    let target_pitch = (cur_pitch + step_pitch).clamp(-pitch_up_limit_rad, pitch_down_limit_rad);
    Ok(([target_yaw, target_pitch], orient(current_pose, [target_yaw, target_pitch])))
}

/// Bounded 3-point world-frame angular velocity estimator (`71416bc7`).
/// Fits OLS `(vyaw, vpitch)` over up to 3 consecutive valid observations in world
/// coordinates `(cur_yaw + dyaw, cur_pitch + dpitch)` using monotonic Soma capture
/// timestamps, resetting cleanly on cue/epoch change, stale gaps, or step jumps.
#[derive(Default)]
struct GazeVelocityTracker {
    cue: Option<ActiveCue>,
    epoch: Option<u64>,
    /// `(capture_mono_ns, world_yaw_rad, world_pitch_rad)`
    samples: VecDeque<(u64, f64, f64)>,
}

impl GazeVelocityTracker {
    fn reset(&mut self) {
        self.cue = None;
        self.epoch = None;
        self.samples.clear();
    }

    /// Record a valid world-frame target observation and return the clamped
    /// `(ff_pitch_rad, ff_yaw_rad)` feed-forward lead delta for `lead_s`.
    #[allow(clippy::too_many_arguments)]
    fn observe(
        &mut self,
        cue: &ActiveCue,
        epoch: u64,
        capture_mono_ns: u64,
        world_yaw_rad: f64,
        world_pitch_rad: f64,
        lead_s: f64,
        max_speed_rad_s: f64,
        jump_reset_rad: f64,
        max_gap_s: f64,
    ) -> (f64, f64) {
        if !world_yaw_rad.is_finite()
            || !world_pitch_rad.is_finite()
            || !lead_s.is_finite()
            || lead_s <= 0.0
        {
            self.reset();
            return (0.0, 0.0);
        }
        let context_changed = self.cue.as_ref() != Some(cue) || self.epoch != Some(epoch);
        let mut unwrapped_yaw = world_yaw_rad;
        if context_changed {
            self.samples.clear();
            self.cue = Some(cue.clone());
            self.epoch = Some(epoch);
        } else if let Some(&(prev_ns, prev_yaw, prev_pitch)) = self.samples.back() {
            if capture_mono_ns <= prev_ns {
                self.samples.clear();
            } else {
                let dt_s = (capture_mono_ns - prev_ns) as f64 * 1e-9;
                let dyaw_wrapped = wrap_pi(world_yaw_rad - prev_yaw);
                let jumped = dyaw_wrapped.abs() > jump_reset_rad
                    || (world_pitch_rad - prev_pitch).abs() > jump_reset_rad;
                if dt_s > max_gap_s || jumped {
                    self.samples.clear();
                } else {
                    unwrapped_yaw = prev_yaw + dyaw_wrapped;
                }
            }
        }
        if self.samples.len() == 3 {
            self.samples.pop_front();
        }
        self.samples
            .push_back((capture_mono_ns, unwrapped_yaw, world_pitch_rad));

        let n = self.samples.len();
        if n < 3 {
            return (0.0, 0.0);
        }
        let t0 = self.samples[0].0;
        let nf = n as f64;
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        let mut sum_p = 0.0;
        for &(t, y, p) in &self.samples {
            sum_x += (t - t0) as f64 * 1e-9;
            sum_y += y;
            sum_p += p;
        }
        let mean_x = sum_x / nf;
        let mean_y = sum_y / nf;
        let mean_p = sum_p / nf;
        let mut denom = 0.0;
        let mut num_y = 0.0;
        let mut num_p = 0.0;
        for &(t, y, p) in &self.samples {
            let dx = (t - t0) as f64 * 1e-9 - mean_x;
            denom += dx * dx;
            num_y += dx * (y - mean_y);
            num_p += dx * (p - mean_p);
        }
        if denom <= 1e-9 {
            return (0.0, 0.0);
        }
        let vyaw = (num_y / denom).clamp(-max_speed_rad_s, max_speed_rad_s);
        let vpitch = (num_p / denom).clamp(-max_speed_rad_s, max_speed_rad_s);
        (vpitch * lead_s, vyaw * lead_s)
    }
}

fn now_unix_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn now_tai_ns() -> i128 {
    (now_unix_s() * 1e9).round() as i128 + UNIX_TO_TAI_NS
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveCue {
    id: Option<Id>,
    text: String,
}

fn is_rest_command(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let stripped = lower.trim_end_matches(|c: char| matches!(c, '.' | '!' | '?'));
    matches!(stripped, "hold" | "hold still" | "rest" | "stop" | "sleep" | "none")
}

#[derive(Debug, PartialEq, Eq)]
enum PostProbeGate {
    Stopped,
    Hold,
    Proceed(ActiveCue),
}

/// Re-read the active cue via `read_cue` and check `stop` immediately *after* the
/// async cue read resolves (`Astra 37290acc`), before anchor retention or `/motion/goto`.
async fn verify_post_probe_cue_and_stop<F, Fut>(
    pre_cue: &ActiveCue,
    stop: &tokio::sync::watch::Receiver<bool>,
    read_cue: F,
) -> PostProbeGate
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Option<ActiveCue>>>,
{
    if *stop.borrow() {
        return PostProbeGate::Stopped;
    }
    let post_cue = match read_cue().await {
        Ok(Some(c)) if c == *pre_cue => c,
        Ok(_) | Err(_) => return PostProbeGate::Hold,
    };
    if *stop.borrow() {
        return PostProbeGate::Stopped;
    }
    PostProbeGate::Proceed(post_cue)
}

/// Read the active cue via `faculties::body::Body::intent()` (complete typed read,
/// returning `Err` if a newer foundation is missing) without retaining any store lock.
/// Note (`Astra 37290acc`): when `config.fixed_intent` is `Some`, it returns before
/// querying `Body::intent()`, so dynamic `rest` commands cannot override a fixed cue.
async fn read_active_cue_async(
    config: &GazeReflexConfig,
    storage: &Storage,
) -> Result<Option<ActiveCue>> {
    if let Some(fixed) = &config.fixed_intent {
        return if is_rest_command(fixed) {
            Ok(None)
        } else {
            Ok(Some(ActiveCue {
                id: None,
                text: fixed.trim().to_owned(),
            }))
        };
    }
    let cfg = config.clone();
    let st = storage.clone();
    tokio::task::spawn_blocking(move || read_active_cue(&cfg, &st))
        .await
        .context("intent reader task panicked")?
}

fn read_active_cue(config: &GazeReflexConfig, storage: &Storage) -> Result<Option<ActiveCue>> {
    if let Some(fixed) = &config.fixed_intent {
        return if is_rest_command(fixed) {
            Ok(None)
        } else {
            Ok(Some(ActiveCue {
                id: None,
                text: fixed.trim().to_owned(),
            }))
        };
    }
    let obs: Option<IntentObservation> = Body::with_storage(storage.clone()).intent()?;
    let Some(obs) = obs else {
        return Ok(None);
    };
    if is_rest_command(&obs.text) {
        return Ok(None);
    }
    let age_s = (now_tai_ns() - obs.tai_ns) as f64 * 1e-9;
    if !age_s.is_finite() || age_s > config.intent_ttl_s {
        return Ok(None);
    }
    Ok(Some(ActiveCue {
        id: Some(obs.id),
        text: obs.text.trim().to_owned(),
    }))
}

#[derive(Default)]
struct StateRing {
    poses: VecDeque<(f64, SomaState)>,
    latest: Option<SomaState>,
}

impl StateRing {
    fn push(&mut self, st: SomaState) -> Result<()> {
        ensure!(
            st.head_pose.iter().flatten().all(|v| v.is_finite())
                && st.joints.t.is_finite()
                && st.joints.body_yaw.is_finite()
                && st.joints.antennas.iter().all(|v| v.is_finite()),
            "nonfinite Soma state"
        );
        if let Some((last_t, _)) = self.poses.back() {
            if st.joints.t < *last_t {
                self.poses.clear();
            }
        }
        if self.poses.back().is_none_or(|(last_t, _)| st.joints.t > *last_t) {
            self.poses.push_back((st.joints.t, st.clone()));
            while self.poses.len() > 256 {
                self.poses.pop_front();
            }
        }
        self.latest = Some(st);
        Ok(())
    }

    /// Pair a frame's `capture_unix_s` strictly to the closest `/state` within `max_skew_s`.
    fn pose_at(&self, capture_unix_s: f64, max_skew_s: f64) -> Option<SomaState> {
        let mut best: Option<(f64, &SomaState)> = None;
        for (t, st) in &self.poses {
            let d = (t - capture_unix_s).abs();
            if d <= max_skew_s && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, st));
            }
        }
        best.map(|(_, st)| st.clone())
    }
}

#[derive(Default)]
struct AnchoredNovelty {
    anchor: Option<Arc<dyn Any + Send + Sync>>,
    cue: Option<ActiveCue>,
    epoch: Option<u64>,
    settled: bool,
    consecutive_skips: u32,
}

impl AnchoredNovelty {
    fn invalidate(&mut self) {
        self.anchor = None;
        self.cue = None;
        self.epoch = None;
        self.settled = false;
        self.consecutive_skips = 0;
    }

    fn active_anchor_for(
        &self,
        cue: &ActiveCue,
        epoch: u64,
        max_hold_ticks: u32,
    ) -> Option<Arc<dyn Any + Send + Sync>> {
        if !self.settled || self.epoch != Some(epoch) || self.cue.as_ref() != Some(cue) {
            return None;
        }
        if max_hold_ticks > 0 && self.consecutive_skips >= max_hold_ticks {
            return None;
        }
        self.anchor.clone()
    }
}

#[derive(Serialize)]
struct GotoBasisBody {
    epoch: u64,
    capture_mono_ns: u64,
}

#[derive(Serialize)]
struct GotoTargetBody {
    head: Pose,
    body_yaw: f64,
    antennas: [f64; 2],
}

#[derive(Serialize)]
struct GotoRequestBody {
    target: GotoTargetBody,
    duration_s: f64,
    basis: GotoBasisBody,
    max_age_ms: u64,
}

#[derive(Default, Clone)]
struct Counters {
    ticks: u64,
    gotos: u64,
    holds_attn: u64,
    holds_static: u64,
    declined_frames: u64,
    reconnects: u64,
}

fn publish_status(
    status: &Arc<Mutex<Status>>,
    running: bool,
    state: &str,
    c: &Counters,
    problem: Option<String>,
) {
    super::update(status, |s| {
        s.gaze_reflex_running = running;
        s.gaze_reflex_state = state.to_owned();
        s.gaze_reflex_ticks = c.ticks;
        s.gaze_reflex_gotos = c.gotos;
        s.gaze_reflex_holds_attn = c.holds_attn;
        s.gaze_reflex_holds_static = c.holds_static;
        s.gaze_reflex_declined_frames = c.declined_frames;
        s.gaze_reflex_reconnects = c.reconnects;
        s.gaze_reflex_problem = problem;
    });
}

async fn fetch_state(client: &reqwest::Client, base: &str) -> Result<SomaState> {
    let bytes = client
        .get(format!("{base}/state"))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    serde_json::from_slice(&bytes).context("parse Soma /state")
}

async fn fetch_lens(
    client: &reqwest::Client,
    base: &str,
    config: &GazeReflexConfig,
) -> Lens {
    let fallback = Lens::Linear([
        config.horizontal_fov.to_radians(),
        config.vertical_fov.to_radians(),
    ]);
    if config.ignore_calibration {
        return fallback;
    }
    let Ok(resp) = client.get(format!("{base}/camera/calibration")).send().await else {
        return fallback;
    };
    if !resp.status().is_success() {
        return fallback;
    }
    let Ok(bytes) = resp.bytes().await else {
        return fallback;
    };
    match serde_json::from_slice::<SomaCalibration>(&bytes) {
        Ok(cal) if cal.size[0] > 0 && cal.size[1] > 0 && cal.fx > 0.0 && cal.fy > 0.0 => {
            Lens::Calibrated(cal)
        }
        _ => fallback,
    }
}

struct FetchedFrame {
    jpeg: Vec<u8>,
    stamp: FrameStamp,
    served_mono_ns: u64,
    lower_bound_capture: bool,
    fetched_at: Instant,
}

async fn fetch_frame(client: &reqwest::Client, base: &str) -> Result<FetchedFrame> {
    let resp = client
        .get(format!("{base}/camera/frame"))
        .send()
        .await?
        .error_for_status()?;
    let frame_hdr = resp
        .headers()
        .get("x-soma-camera-frame")
        .context("missing x-soma-camera-frame header")?
        .to_str()
        .context("non-UTF8 x-soma-camera-frame")?;
    let stamp = parse_frame_header(frame_hdr)?;
    let served_mono_ns: u64 = resp
        .headers()
        .get("x-soma-served-mono-ns")
        .context("missing x-soma-served-mono-ns header")?
        .to_str()
        .context("non-UTF8 x-soma-served-mono-ns")?
        .trim()
        .parse()
        .context("parse x-soma-served-mono-ns")?;
    let lower_bound_capture = resp
        .headers()
        .get("x-soma-capture-bound")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("lower-bound"));
    let jpeg = resp.bytes().await?.to_vec();
    let fetched_at = Instant::now();
    Ok(FetchedFrame {
        jpeg,
        stamp,
        served_mono_ns,
        lower_bound_capture,
        fetched_at,
    })
}

fn frame_age_ms(frame: &FetchedFrame) -> u64 {
    let soma_age_ns = frame
        .served_mono_ns
        .saturating_sub(frame.stamp.capture_mono_ns);
    let local_elapsed_ns = frame.fetched_at.elapsed().as_nanos() as u64;
    soma_age_ns.saturating_add(local_elapsed_ns) / 1_000_000
}

pub(crate) fn spawn(
    config: GazeReflexConfig,
    session: GazeReflexSession,
    prober: Option<Arc<dyn GazeProber>>,
    stop: tokio::sync::watch::Receiver<bool>,
    status: Arc<Mutex<Status>>,
) -> Result<JoinHandle<Result<()>>> {
    #[cfg(test)]
    let resolved_prober = config.prober_override.clone().or(prober);
    #[cfg(not(test))]
    let resolved_prober = prober;

    Ok(thread::Builder::new()
        .name("erlkonig-gaze-reflex".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build gaze-reflex tokio runtime")?;
            let res = rt.block_on(run_loop(config, session, resolved_prober, stop, status.clone()));
            if let Err(err) = &res {
                eprintln!("gaze reflex stopped: {err:#}");
                super::update(&status, |s| {
                    s.gaze_reflex_running = false;
                    s.gaze_reflex_state = "failed".into();
                    s.gaze_reflex_problem = Some(format!("{err:#}"));
                });
            }
            res
        })?)
}

async fn sleep_or_stop(dur: Duration, stop: &mut tokio::sync::watch::Receiver<bool>) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => *stop.borrow(),
        res = stop.changed() => res.is_err() || *stop.borrow(),
    }
}

async fn run_loop(
    config: GazeReflexConfig,
    session: GazeReflexSession,
    prober: Option<Arc<dyn GazeProber>>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    status: Arc<Mutex<Status>>,
) -> Result<()> {
    let mut counters = Counters::default();
    publish_status(&status, true, "starting", &counters, None);

    let Some(prober) = prober else {
        publish_status(
            &status,
            false,
            "failed",
            &counters,
            Some("gaze reflex requires an embedded Nano model".into()),
        );
        anyhow::bail!("gaze reflex requires an embedded Nano model");
    };

    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(config.probe_timeout_ms.max(1500)))
        .build()
        .context("build Soma HTTP client")?;
    let state_client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(800))
        .build()
        .context("build Soma state HTTP client")?;

    let base = config.soma_url.trim().trim_end_matches('/').to_owned();
    let tick_period = Duration::from_secs_f64(1.0 / config.hz);
    let backoff = Duration::from_millis(config.reconnect_backoff_ms);
    let max_skew_s = config.pose_pair_max_skew_ms as f64 * 1e-3;
    let settle_rad = config.novelty_settle_deg.to_radians();
    let max_step_rad = config.max_step_deg.to_radians();
    let yaw_limit_rad = config.yaw_limit_deg.to_radians();
    let pitch_down_rad = config.pitch_limit_deg.to_radians();
    let pitch_up_rad = config.pitch_up_limit_deg.to_radians();
    let duration_s = (1.0 / config.hz).clamp(0.15, 1.0);

    let ring = Arc::new(Mutex::new(StateRing::default()));
    let state_stop = Arc::new(AtomicBool::new(false));
    let state_task = {
        let ring = Arc::clone(&ring);
        let state_stop = Arc::clone(&state_stop);
        let base = base.clone();
        let mut rx_stop = stop.clone();
        tokio::spawn(async move {
            while !state_stop.load(Ordering::Relaxed) && !*rx_stop.borrow() {
                if let Ok(st) = fetch_state(&state_client, &base).await {
                    let _ = ring.lock().unwrap_or_else(|p| p.into_inner()).push(st);
                }
                if sleep_or_stop(Duration::from_millis(20), &mut rx_stop).await {
                    break;
                }
            }
        })
    };

    if config.fixed_intent.is_some() && !config.dry_run {
        eprintln!(
            "gaze-reflex: fixed_intent is configured; dynamic Body::intent() rest commands will not override it (use only for mock/static setups)"
        );
    }
    let ff_lead_s = config.feed_forward_lead_s;
    let ff_max_speed_rad_s = config.feed_forward_max_speed_deg_s.to_radians();
    let ff_jump_reset_rad = config.feed_forward_jump_reset_deg.to_radians();
    let ff_max_gap_s = (3.0 / config.hz).max(0.5);

    let mut lens: Option<Lens> = None;
    let mut novelty = AnchoredNovelty::default();
    let mut velocity = GazeVelocityTracker::default();
    let mut last_frame: Option<(u64, u64)> = None;

    while !*stop.borrow() {
        let tick_start = Instant::now();

        // 1. Read active intent from the owner's single SharedPile FD (zero lock held across GPU).
        let pre_cue = match read_active_cue_async(&config, &session.storage).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                novelty.invalidate();
                velocity.reset();
                publish_status(&status, true, "holding", &counters, None);
                if sleep_or_stop(tick_period, &mut stop).await {
                    break;
                }
                continue;
            }
            Err(err) => {
                novelty.invalidate();
                velocity.reset();
                publish_status(&status, true, "holding", &counters, Some(format!("intent read: {err:#}")));
                if sleep_or_stop(backoff, &mut stop).await {
                    break;
                }
                continue;
            }
        };

        // 2. Refresh /state and check torque before touching the camera or GPU.
        match fetch_state(&client, &base).await {
            Ok(st) => {
                let torque = st.torque;
                let _ = ring.lock().unwrap_or_else(|p| p.into_inner()).push(st);
                if !torque {
                    novelty.invalidate();
                velocity.reset();
                    publish_status(&status, true, "holding", &counters, None);
                    if sleep_or_stop(tick_period, &mut stop).await {
                        break;
                    }
                    continue;
                }
            }
            Err(err) => {
                novelty.invalidate();
                velocity.reset();
                lens = None;
                counters.reconnects += 1;
                publish_status(
                    &status,
                    true,
                    "reconnecting",
                    &counters,
                    Some(format!("soma /state: {err:#}")),
                );
                if sleep_or_stop(backoff, &mut stop).await {
                    break;
                }
                continue;
            }
        }

        if lens.is_none() {
            lens = Some(fetch_lens(&client, &base, &config).await);
        }

        // 3. Fetch latest held JPEG frame + monotonic/unix timestamps + capture bound header.
        let frame = match fetch_frame(&client, &base).await {
            Ok(f) => f,
            Err(err) => {
                novelty.invalidate();
                velocity.reset();
                counters.reconnects += 1;
                publish_status(
                    &status,
                    true,
                    "reconnecting",
                    &counters,
                    Some(format!("soma /camera/frame: {err:#}")),
                );
                if sleep_or_stop(backoff, &mut stop).await {
                    break;
                }
                continue;
            }
        };

        if last_frame == Some((frame.stamp.epoch, frame.stamp.seq)) {
            if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
                break;
            }
            continue;
        }
        last_frame = Some((frame.stamp.epoch, frame.stamp.seq));

        // Refuse frames with lower-bound capture timestamps, excessive age, or no paired capture pose.
        if frame.lower_bound_capture || frame_age_ms(&frame) > config.max_frame_age_ms {
            counters.declined_frames += 1;
            publish_status(&status, true, "watching", &counters, None);
            if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
                break;
            }
            continue;
        }
        let capture_unix_s = frame.stamp.capture_unix_ns as f64 * 1e-9;
        let Some(capture_state) = ring
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pose_at(capture_unix_s, max_skew_s)
        else {
            counters.declined_frames += 1;
            publish_status(&status, true, "watching", &counters, None);
            if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
                break;
            }
            continue;
        };
        if !capture_state.torque {
            novelty.invalidate();
                velocity.reset();
            publish_status(&status, true, "holding", &counters, None);
            if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
                break;
            }
            continue;
        }

        // 4. Run stateless in-process Nano gaze probe on blocking pool (no store lock held!).
        let anchor_in = novelty.active_anchor_for(
            &pre_cue,
            frame.stamp.epoch,
            config.novelty_max_hold_ticks,
        );
        let probe_req = GazeProbeRequest {
            jpeg_bytes: frame.jpeg.clone(),
            cue: pre_cue.text.clone(),
            attn_width: config.attn_width,
            attn_height: config.attn_height,
            max_slot: config.max_slot,
            attn_min_mass: config.attn_min_mass,
            attn_min_box3: config.attn_min_box3,
            attn_min_top9: config.attn_min_top9,
            presence_min_mass: config.presence_min_mass,
            novelty_max_cos: config.novelty_max_cos,
            anchor: anchor_in,
            timeout: Duration::from_millis(config.probe_timeout_ms),
        };
        let prober_clone = Arc::clone(&prober);
        let probe_res = tokio::task::spawn_blocking(move || prober_clone.probe(probe_req)).await;
        let probe_out = match probe_res {
            Ok(Ok(GazeProbeResult::Unbound)) => {
                novelty.invalidate();
                velocity.reset();
                publish_status(&status, true, "waiting_model", &counters, None);
                if sleep_or_stop(backoff, &mut stop).await {
                    break;
                }
                continue;
            }
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                novelty.invalidate();
                velocity.reset();
                publish_status(
                    &status,
                    true,
                    "watching",
                    &counters,
                    Some(format!("gaze probe: {err:#}")),
                );
                if sleep_or_stop(backoff, &mut stop).await {
                    break;
                }
                continue;
            }
            Err(join_err) => {
                novelty.invalidate();
                velocity.reset();
                publish_status(
                    &status,
                    true,
                    "watching",
                    &counters,
                    Some(format!("gaze probe task: {join_err}")),
                );
                if sleep_or_stop(backoff, &mut stop).await {
                    break;
                }
                continue;
            }
        };

        // 5. Post-inference re-check BEFORE dispatching POST /motion/goto or retaining anchor
        //    (Astra 99f60755, Astra 37290acc & Pisib afa8cb88: catches rest, expiry, cue change,
        //    incomplete read, torque-off, shutdown during cue await, and frame aging).
        let post_cue = match verify_post_probe_cue_and_stop(&pre_cue, &stop, || {
            read_active_cue_async(&config, &session.storage)
        })
        .await
        {
            PostProbeGate::Stopped => {
                novelty.invalidate();
                velocity.reset();
                break;
            }
            PostProbeGate::Hold => {
                novelty.invalidate();
                velocity.reset();
                publish_status(&status, true, "holding", &counters, None);
                if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
                    break;
                }
                continue;
            }
            PostProbeGate::Proceed(c) => c,
        };
        let latest_torque = ring
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .latest
            .as_ref()
            .is_some_and(|st| st.torque);
        if !latest_torque {
            novelty.invalidate();
                velocity.reset();
            publish_status(&status, true, "holding", &counters, None);
            if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
                break;
            }
            continue;
        }
        if frame_age_ms(&frame) > config.max_frame_age_ms {
            counters.declined_frames += 1;
            publish_status(&status, true, "watching", &counters, None);
            if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
                break;
            }
            continue;
        }

        counters.ticks += 1;
        match probe_out {
            GazeProbeResult::Unbound => unreachable!(),
            GazeProbeResult::NoveltyHold { .. } => {
                velocity.reset();
                novelty.consecutive_skips = novelty.consecutive_skips.saturating_add(1);
                counters.holds_static += 1;
                publish_status(&status, true, "watching", &counters, None);
            }
            GazeProbeResult::Evaluated {
                u,
                v,
                should_hold,
                anchor,
                ..
            } => {
                if should_hold {
                    velocity.reset();
                    counters.holds_attn += 1;
                    // Static empty-room anchor skips redundant LLM passes until scene/cue changes.
                    novelty.anchor = Some(anchor);
                    novelty.cue = Some(post_cue);
                    novelty.epoch = Some(frame.stamp.epoch);
                    novelty.settled = true;
                    novelty.consecutive_skips = 0;
                    publish_status(&status, true, "watching", &counters, None);
                } else {
                    let ray = lens.as_ref().unwrap().head_ray(u, v)?;
                    let (dpitch, dyaw) = ray_to_head_delta(ray)?;
                    let (world_yaw, world_pitch) =
                        world_ray_bearings(&capture_state.head_pose, ray)?;
                    let (ff_pitch, ff_yaw) = velocity.observe(
                        &post_cue,
                        frame.stamp.epoch,
                        frame.stamp.capture_mono_ns,
                        world_yaw,
                        world_pitch,
                        ff_lead_s,
                        ff_max_speed_rad_s,
                        ff_jump_reset_rad,
                        ff_max_gap_s,
                    );
                    let is_settled = dpitch.abs() <= settle_rad
                        && dyaw.abs() <= settle_rad
                        && ff_pitch.abs() <= settle_rad
                        && ff_yaw.abs() <= settle_rad;
                    if is_settled {
                        novelty.anchor = Some(anchor);
                        novelty.cue = Some(post_cue);
                        novelty.epoch = Some(frame.stamp.epoch);
                        novelty.settled = true;
                        novelty.consecutive_skips = 0;
                    } else {
                        // Moving target: drop static novelty anchor while keeping velocity history!
                        novelty.invalidate();
                    }
                    let (_angles, target_pose) = apply_delta_clamped(
                        capture_state.head_pose,
                        dpitch,
                        dyaw,
                        ff_pitch,
                        ff_yaw,
                        config.kp,
                        max_step_rad,
                        yaw_limit_rad,
                        pitch_up_rad,
                        pitch_down_rad,
                    )?;
                    if !config.dry_run {
                        let body = GotoRequestBody {
                            target: GotoTargetBody {
                                head: target_pose,
                                body_yaw: capture_state.joints.body_yaw,
                                antennas: capture_state.joints.antennas,
                            },
                            duration_s,
                            basis: GotoBasisBody {
                                epoch: frame.stamp.epoch,
                                capture_mono_ns: frame.stamp.capture_mono_ns,
                            },
                            max_age_ms: config.max_frame_age_ms,
                        };
                        match client.post(format!("{base}/motion/goto")).json(&body).send().await {
                            Ok(resp) if resp.status().is_success() => {
                                counters.gotos += 1;
                                publish_status(&status, true, "watching", &counters, None);
                            }
                            Ok(resp) if resp.status() == reqwest::StatusCode::CONFLICT => {
                                // Soma admission refused stale_order / too_old — non-fatal.
                                counters.declined_frames += 1;
                                publish_status(&status, true, "watching", &counters, None);
                            }
                            Ok(resp) => {
                                counters.reconnects += 1;
                                publish_status(
                                    &status,
                                    true,
                                    "reconnecting",
                                    &counters,
                                    Some(format!("soma /motion/goto HTTP {}", resp.status())),
                                );
                            }
                            Err(err) => {
                                counters.reconnects += 1;
                                publish_status(
                                    &status,
                                    true,
                                    "reconnecting",
                                    &counters,
                                    Some(format!("soma /motion/goto: {err:#}")),
                                );
                            }
                        }
                    } else {
                        publish_status(&status, true, "watching", &counters, None);
                    }
                }
            }
        }

        if sleep_or_stop(tick_period.saturating_sub(tick_start.elapsed()), &mut stop).await {
            break;
        }
    }

    state_stop.store(true, Ordering::Relaxed);
    let _ = state_task.await;
    publish_status(&status, false, "stopped", &counters, None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cfg() -> serde_json::Value {
        serde_json::json!({
            "workspace": "private",
            "soma_url": "http://127.0.0.1:9999"
        })
    }

    #[test]
    fn gaze_reflex_config_validates_boundaries() {
        let base = sample_cfg();
        serde_json::from_value::<GazeReflexConfig>(base.clone())
            .unwrap()
            .validate()
            .unwrap();
        for (key, val) in [
            ("soma_url", serde_json::json!("file:///tmp/x")),
            ("soma_url", serde_json::json!("http://user:pass@127.0.0.1:8000")),
            ("workspace", serde_json::json!("   ")),
            ("attn_width", serde_json::json!(300)),
            ("max_slot", serde_json::json!(12)),
            ("attn_min_top9", serde_json::json!(1.5)),
            ("hz", serde_json::json!(0.0)),
            ("intent_ttl_s", serde_json::json!(-5.0)),
        ] {
            let mut v = base.clone();
            v[key] = val;
            assert!(
                serde_json::from_value::<GazeReflexConfig>(v)
                    .unwrap()
                    .validate()
                    .is_err(),
                "{key}"
            );
        }
        let mut unknown = base;
        unknown["bogus"] = true.into();
        assert!(serde_json::from_value::<GazeReflexConfig>(unknown).is_err());
        assert!(GazeReflexConfig::from_json_file(Path::new("relative.json")).is_err());
    }

    #[test]
    fn frame_header_and_pose_pairing_enforce_skew_bounds() {
        let st = parse_frame_header("7,42,1700000000500000000,9000000000").unwrap();
        assert_eq!(
            st,
            FrameStamp {
                epoch: 7,
                seq: 42,
                capture_unix_ns: 1_700_000_000_500_000_000,
                capture_mono_ns: 9_000_000_000,
            }
        );
        assert!(parse_frame_header("7,42,100").is_err());

        let mut ring = StateRing::default();
        let pose_a = orient(
            [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]],
            [0.0, 0.0],
        );
        let pose_b = orient(pose_a, [10.0_f64.to_radians(), 0.0]);
        ring.push(SomaState {
            head_pose: pose_a,
            joints: SomaJoints { t: 100.00, body_yaw: 0.0, antennas: [0.0, 0.0] },
            torque: true,
        })
        .unwrap();
        ring.push(SomaState {
            head_pose: pose_b,
            joints: SomaJoints { t: 100.25, body_yaw: 0.0, antennas: [0.0, 0.0] },
            torque: true,
        })
        .unwrap();

        // Capture at t=100.02 pairs strictly to pose A (0.02s skew), not pose B (0.23s skew).
        let paired = ring.pose_at(100.02, 0.10).unwrap();
        assert!((pose_to_rpy(&paired.head_pose)[2] - 0.0).abs() < 1e-6);

        // Capture at t=100.13 has >0.10s skew to both A and B -> declined cleanly.
        assert!(ring.pose_at(100.13, 0.10).is_none());
    }


    #[test]
    fn velocity_tracker_cuts_sweep_lag_holds_noisy_still_and_resets_on_jump_or_cue_change() {
        let cue_a = ActiveCue {
            id: None,
            text: "look at the face".into(),
        };
        let cue_b = ActiveCue {
            id: None,
            text: "look at the guitar".into(),
        };
        let dt_ns = 200_000_000u64; // 5 Hz
        let max_step = 15.0f64.to_radians();
        let yaw_lim = 35.0f64.to_radians();
        let pitch_up = 12.0f64.to_radians();
        let pitch_dn = 20.0f64.to_radians();
        let max_speed = 60.0f64.to_radians();
        let jump_reset = 25.0f64.to_radians();

        let run_sim = |lead_s: f64| -> (f64, f64, f64) {
            let mut tracker = GazeVelocityTracker::default();
            let mut head_yaw = -25.0f64.to_radians();
            let mut sweep_sq_err = 0.0f64;
            let mut sweep_n = 0usize;
            let mut t_ns = 1_000_000_000u64;

            // Phase 1: 10 ticks sweeping at +30 deg/s (-25 deg -> +29 deg)
            for k in 0..10 {
                let target_yaw = (-25.0 + 30.0 * (k as f64) * 0.2).to_radians();
                let dyaw = target_yaw - head_yaw;
                let (ff_p, ff_y) = tracker.observe(
                    &cue_a,
                    1,
                    t_ns,
                    head_yaw + dyaw,
                    0.0,
                    lead_s,
                    max_speed,
                    jump_reset,
                    0.6,
                );
                let pose = orient(
                    [
                        [1.0, 0.0, 0.0, 0.0],
                        [0.0, 1.0, 0.0, 0.0],
                        [0.0, 0.0, 1.0, 0.0],
                        [0.0, 0.0, 0.0, 1.0],
                    ],
                    [head_yaw, 0.0],
                );
                let ([next_yaw, _], _) = apply_delta_clamped(
                    pose, 0.0, dyaw, ff_p, ff_y, 0.7, max_step, yaw_lim, pitch_up, pitch_dn,
                )
                .unwrap();
                // Measure error at next tick arrival (target has advanced +6 deg during 200 ms goto)
                let next_target = (-25.0 + 30.0 * ((k + 1) as f64) * 0.2).to_radians();
                if k >= 3 {
                    let err_deg = (next_yaw - next_target).to_degrees();
                    sweep_sq_err += err_deg * err_deg;
                    sweep_n += 1;
                }
                head_yaw = next_yaw;
                t_ns += dt_ns;
            }
            let sweep_rms_deg = (sweep_sq_err / sweep_n as f64).sqrt();

            // Phase 2: 50 deg step jump (+29 deg -> -21 deg): velocity must reset to 0!
            let jump_target = (-21.0f64).to_radians();
            let dyaw_jump = jump_target - head_yaw;
            let (ff_pj, ff_yj) = tracker.observe(
                &cue_a,
                1,
                t_ns,
                head_yaw + dyaw_jump,
                0.0,
                lead_s,
                max_speed,
                jump_reset,
                0.6,
            );
            t_ns += dt_ns;

            // Phase 3: Still target at 0 deg with +-0.75 deg alternating observation noise
            tracker.reset();
            let mut max_still_deg = 0.0f64;
            let mut still_head = 0.0f64;
            for k in 0..8 {
                let noise: f64 = if k % 2 == 0 { 0.75 } else { -0.75 };
                let obs = noise.to_radians();
                let dyaw = obs - still_head;
                let (ff_p, ff_y) = tracker.observe(
                    &cue_a,
                    1,
                    t_ns,
                    still_head + dyaw,
                    0.0,
                    lead_s,
                    max_speed,
                    jump_reset,
                    0.6,
                );
                let pose = orient(
                    [
                        [1.0, 0.0, 0.0, 0.0],
                        [0.0, 1.0, 0.0, 0.0],
                        [0.0, 0.0, 1.0, 0.0],
                        [0.0, 0.0, 0.0, 1.0],
                    ],
                    [still_head, 0.0],
                );
                let ([next_yaw, _], _) = apply_delta_clamped(
                    pose, 0.0, dyaw, ff_p, ff_y, 0.7, max_step, yaw_lim, pitch_up, pitch_dn,
                )
                .unwrap();
                max_still_deg = max_still_deg.max(next_yaw.to_degrees().abs());
                still_head = next_yaw;
                t_ns += dt_ns;
            }
            assert_eq!(ff_pj, 0.0);
            (sweep_rms_deg, ff_yj.to_degrees().abs(), max_still_deg)
        };

        let (base_rms, _, _) = run_sim(0.0);
        let (ff_rms, jump_ff_deg, max_still_deg) = run_sim(0.30);
        assert!(
            ff_rms * 2.0 < base_rms,
            "3-point feed-forward must cut sweep RMS > 2x (base={base_rms:.2} deg, ff={ff_rms:.2} deg)"
        );
        assert_eq!(
            jump_ff_deg, 0.0,
            "50 deg jump must reset velocity cleanly with zero velocity overshoot"
        );
        assert!(
            max_still_deg < 1.5,
            "noisy still target must stay calm under 3-point OLS (max={max_still_deg:.2} deg)"
        );

        // Cue change and epoch change must immediately zero velocity (after 3-point warmup).
        let mut tr = GazeVelocityTracker::default();
        let (_, v0) = tr.observe(&cue_a, 1, 1_000_000_000, 0.0, 0.0, 0.3, max_speed, jump_reset, 0.6);
        let (_, v1) = tr.observe(&cue_a, 1, 1_200_000_000, 0.1, 0.0, 0.3, max_speed, jump_reset, 0.6);
        let (_, v2) = tr.observe(&cue_a, 1, 1_400_000_000, 0.2, 0.0, 0.3, max_speed, jump_reset, 0.6);
        assert_eq!(v0, 0.0);
        assert_eq!(v1, 0.0, "2-point window must wait for 3rd sample");
        assert!(v2 > 0.05);
        let (_, v_cue) = tr.observe(&cue_b, 1, 1_600_000_000, 0.3, 0.0, 0.3, max_speed, jump_reset, 0.6);
        assert_eq!(v_cue, 0.0, "cue change must reset velocity");
        let _ = tr.observe(&cue_b, 1, 1_800_000_000, 0.4, 0.0, 0.3, max_speed, jump_reset, 0.6);
        let (_, v_b3) = tr.observe(&cue_b, 1, 2_000_000_000, 0.5, 0.0, 0.3, max_speed, jump_reset, 0.6);
        assert!(v_b3 > 0.05);
        let (_, v_ep) = tr.observe(&cue_b, 2, 2_200_000_000, 0.6, 0.0, 0.3, max_speed, jump_reset, 0.6);
        assert_eq!(v_ep, 0.0, "epoch change must reset velocity");

        // Config validation rejects invalid feed-forward bounds.
        let mut bad = sample_cfg();
        bad["feed_forward_lead_s"] = serde_json::json!(-0.1);
        assert!(serde_json::from_value::<GazeReflexConfig>(bad).unwrap().validate().is_err());
        let mut bad2 = sample_cfg();
        bad2["feed_forward_max_speed_deg_s"] = serde_json::json!(0.0);
        assert!(serde_json::from_value::<GazeReflexConfig>(bad2).unwrap().validate().is_err());
    }

    #[test]
    fn post_probe_gate_aborts_if_stop_flips_during_cue_await() {
        // Astra 37290acc exact interleaving: shutdown is requested WHILE the post-probe
        // cue read awaits, and the cue read returns the unchanged pre_cue. Gate MUST return
        // PostProbeGate::Stopped (never Proceed -> zero anchor retained, zero POST sent).
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let cue = ActiveCue {
                id: None,
                text: "look at the face".into(),
            };
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

            let cue_clone = cue.clone();
            let cue_ret = cue.clone();
            let gate_task = tokio::spawn(async move {
                verify_post_probe_cue_and_stop(&cue_clone, &stop_rx, move || async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    Ok(Some(cue_ret))
                })
                .await
            });

            entered_rx.await.unwrap();
            // Shutdown arrives mid-await!
            stop_tx.send(true).unwrap();
            release_tx.send(()).unwrap();

            let outcome = gate_task.await.unwrap();
            assert_eq!(
                outcome,
                PostProbeGate::Stopped,
                "shutdown arriving during post-probe cue await must abort before anchor or POST"
            );
        });
    }



    #[test]
    fn velocity_tracker_moving_camera_stationary_target_and_mono_clock_regressions() {
        // Astra 9ceb59b3 moving-camera control:
        // Stationary target at +10 deg world yaw while capture head pose moves 0 -> +4 -> +8 deg
        // (ray errors +10, +6, +2 deg, pitch/roll 0). World target stays +10 deg throughout,
        // so velocity lead MUST be 0.0 and commands MUST match lead_s == 0.0 identically.
        let cue = ActiveCue {
            id: None,
            text: "look at the cup".into(),
        };
        let max_step = 15.0f64.to_radians();
        let yaw_lim = 35.0f64.to_radians();
        let pitch_up = 12.0f64.to_radians();
        let pitch_dn = 20.0f64.to_radians();
        let max_speed = 60.0f64.to_radians();
        let jump_reset = 25.0f64.to_radians();

        let mut tracker = GazeVelocityTracker::default();
        let steps = [
            (1_000_000_000u64, 0.0f64, 10.0f64),
            (1_200_000_000u64, 4.0f64, 6.0f64),
            (1_400_000_000u64, 8.0f64, 2.0f64),
        ];
        for (t_ns, pose_yaw_deg, ray_err_deg) in steps {
            let pose = orient(
                [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
                [pose_yaw_deg.to_radians(), 0.0],
            );
            let [_roll, cur_pitch, cur_yaw] = pose_to_rpy(&pose);
            let dyaw = ray_err_deg.to_radians();
            let (ff_p, ff_y) = tracker.observe(
                &cue,
                1,
                t_ns,
                cur_yaw + dyaw,
                cur_pitch,
                0.30,
                max_speed,
                jump_reset,
                0.6,
            );
            assert!(ff_p.abs() < 1e-12 && ff_y.abs() < 1e-12, "stationary world target must produce 0 velocity lead, got ({ff_p}, {ff_y})");
            let (angles_ff, _) = apply_delta_clamped(
                pose, 0.0, dyaw, ff_p, ff_y, 0.7, max_step, yaw_lim, pitch_up, pitch_dn,
            )
            .unwrap();
            let (angles_base, _) = apply_delta_clamped(
                pose, 0.0, dyaw, 0.0, 0.0, 0.7, max_step, yaw_lim, pitch_up, pitch_dn,
            )
            .unwrap();
            assert!((angles_ff[0] - angles_base[0]).abs() < 1e-12);
            assert!((angles_ff[1] - angles_base[1]).abs() < 1e-12);
        }

        // Timestamp repeat (t == prev) and regression (t < prev) must start fresh with 0 lead.
        let mut tr = GazeVelocityTracker::default();
        let _ = tr.observe(&cue, 1, 2_000_000_000, 0.00, 0.0, 0.30, max_speed, jump_reset, 0.6);
        let _ = tr.observe(&cue, 1, 2_100_000_000, 0.05, 0.0, 0.30, max_speed, jump_reset, 0.6);
        let (_, v_ok) = tr.observe(&cue, 1, 2_200_000_000, 0.10, 0.0, 0.30, max_speed, jump_reset, 0.6);
        assert!(v_ok > 0.05);
        let (_, v_rep) = tr.observe(&cue, 1, 2_200_000_000, 0.15, 0.0, 0.30, max_speed, jump_reset, 0.6);
        assert_eq!(v_rep, 0.0, "timestamp repeat must reset history");
        let _ = tr.observe(&cue, 1, 2_300_000_000, 0.20, 0.0, 0.30, max_speed, jump_reset, 0.6);
        let (_, v_ok2) = tr.observe(&cue, 1, 2_400_000_000, 0.25, 0.0, 0.30, max_speed, jump_reset, 0.6);
        assert!(v_ok2 > 0.05);
        let (_, v_reg) = tr.observe(&cue, 1, 2_300_000_000, 0.30, 0.0, 0.30, max_speed, jump_reset, 0.6);
        assert_eq!(v_reg, 0.0, "timestamp regression must reset history");
    }



    #[test]
    fn velocity_tracker_mixed_axis_pitch_motion_and_pi_wrap() {
        // Exact counterexample from Astra (be8e4dab) & Pisib (c772a232):
        // Stationary distant world target at yaw=+20 deg, pitch=0 deg (`(cos 20, sin 20, 0)`),
        // while camera head pitches p = 0, 10, 20 deg at 0.2 s intervals (roll=yaw=0).
        // Head ray is R^T * target = (cos p * cos 20, sin 20, sin p * cos 20).
        // Rotating back via `world_ray_bearings` must recover exact (+20, 0) and 0.0 lead!
        let cue = ActiveCue {
            id: None,
            text: "look at the lamp".into(),
        };
        let max_speed = 60.0f64.to_radians();
        let jump_reset = 25.0f64.to_radians();
        let target_yaw = 20.0f64.to_radians();
        let target_world = [target_yaw.cos(), target_yaw.sin(), 0.0];

        let mut tracker = GazeVelocityTracker::default();
        for (k, pitch_deg) in [0.0f64, 10.0, 20.0].into_iter().enumerate() {
            let p = pitch_deg.to_radians();
            let pose = orient(
                [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
                [0.0, p],
            );
            let head_ray = [
                pose[0][0] * target_world[0] + pose[1][0] * target_world[1] + pose[2][0] * target_world[2],
                pose[0][1] * target_world[0] + pose[1][1] * target_world[1] + pose[2][1] * target_world[2],
                pose[0][2] * target_world[0] + pose[1][2] * target_world[1] + pose[2][2] * target_world[2],
            ];
            let (wy, wp) = world_ray_bearings(&pose, head_ray).unwrap();
            assert!((wy - target_yaw).abs() < 1e-12, "world yaw drift at p={pitch_deg}: {wy}");
            assert!(wp.abs() < 1e-12, "world pitch drift at p={pitch_deg}: {wp}");
            let (ff_p, ff_y) = tracker.observe(
                &cue,
                1,
                1_000_000_000 + (k as u64) * 200_000_000,
                wy,
                wp,
                0.30,
                max_speed,
                jump_reset,
                0.6,
            );
            assert!(
                ff_p.abs() < 1e-12 && ff_y.abs() < 1e-12,
                "mixed-axis stationary target must yield zero lead at p={pitch_deg}, got ({ff_p}, {ff_y})"
            );
        }

        // Yaw wrapping across +-pi (+177 -> +179 -> -179 deg at +10 deg/s, negative-x world ray)
        // must NOT trigger jump_reset and must produce exact +10 deg/s * 0.30 s = +3.0 deg lead!
        let mut wrap_tr = GazeVelocityTracker::default();
        let mut last_ff_y = 0.0;
        for (k, yaw_deg) in [177.0f64, 179.0, -179.0].into_iter().enumerate() {
            let y = yaw_deg.to_radians();
            let pose = orient(
                [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
                [std::f64::consts::PI, 0.0],
            );
            let target_w = [y.cos(), y.sin(), 0.0];
            let head_ray = [
                pose[0][0] * target_w[0] + pose[1][0] * target_w[1],
                pose[0][1] * target_w[0] + pose[1][1] * target_w[1],
                0.0,
            ];
            let (wy, wp) = world_ray_bearings(&pose, head_ray).unwrap();
            let (_ff_p, ff_y) = wrap_tr.observe(
                &cue,
                1,
                2_000_000_000 + (k as u64) * 200_000_000,
                wy,
                wp,
                0.30,
                max_speed,
                jump_reset,
                0.6,
            );
            last_ff_y = ff_y;
        }
        assert!(
            (last_ff_y.to_degrees() - 3.0).abs() < 1e-9,
            "crossing +-pi at +10 deg/s with 0.30s lead must yield +3.0 deg, got {:.6}",
            last_ff_y.to_degrees()
        );
    }

}
