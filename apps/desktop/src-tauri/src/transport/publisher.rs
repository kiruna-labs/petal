//! Publish side: connect to a LiveKit room and publish a custom video track
//! fed by captured window frames (SPEC.md §4.1 capture -> §4.3 transport).
//!
//! ## Pixel format / conversion
//!
//! `NativeVideoSource::capture_frame` is generic over the frame buffer type.
//! The screen path publishes SCK's owned `420v` `CVPixelBuffer` as a libwebrtc
//! `NativeBuffer`, so VideoToolbox can consume the IOSurface directly. The #178
//! NV12->I420 path remains as the automatic fallback when native delivery is
//! disabled or fails; the older Apple-BGRA -> I420 converter remains for
//! synthetic/test payloads.
//!
//! **libyuv naming trap (issue #24, real user-visible bug):** libyuv
//! names formats by the WORD layout, Apple by the BYTE order. Apple's
//! `kCVPixelFormatType_32BGRA` (bytes B,G,R,A) is libyuv's **"ARGB"**;
//! libyuv's "BGRA" means bytes A,R,G,B.
//! Using `rs_BGRAToI420` here shifted every channel by one byte -- the
//! opaque alpha (0xFF) landed in blue, tinting every share strongly
//! blue/purple on all receivers. The correct call for Apple-BGRA input is
//! `rs_ARGBToI420`.
//!
//! ## VideoToolbox hardware encode
//!
//! `TrackPublishOptions.video_encoder = VideoEncoderBackend::VideoToolbox`
//! requests Apple's hardware H.264 encoder explicitly. This is NOT custom
//! FFI code we wrote -- it's a one-line preference passed into libwebrtc's
//! (Rust-bound) encoder factory selection, confirming SPEC.md's "VideoToolbox
//! HW encode" requirement is satisfied by the transport/SDK layer itself on
//! macOS, not something the M0 spike needed to hand-roll. We verify this
//! isn't just a silently-ignored preference by reading back
//! `RtcStats::OutboundRtp.outbound.encoder_implementation` after publish
//! starts (see `log_encoder_once` below) -- if VideoToolbox isn't actually
//! in use, that stats field will say so (e.g. "libvpx"/"OpenH264"/generic
//! names) rather than an Apple-specific string, and we log it either way
//! instead of assuming.
//!
//! The deeper #182 VideoToolbox knobs (`RealTime`,
//! `AllowFrameReordering=false`, `EnableLowLatencyRateControl`, GOP/IDR
//! interval) are inside libwebrtc's prebuilt VideoToolbox encoder. The pinned
//! public LiveKit/libwebrtc Rust APIs expose encoder backend selection,
//! bitrate/fps, frame metadata, keyframe/PLI counters, and encoder stats, but
//! not those VTCompressionSession properties or a force-keyframe/PLI method.
//! Do not vendor the SDK to reach them; keep the public surface and use
//! the project history as the scoped gap record.
//!
//! ## No in-band H.264 VUI/SPS color signaling (#47, accepted limitation)
//!
//! Petal signals capture color space (`VideoColorProfile`) out-of-band via
//! `PETAL_WINDOW_COLOR_PROFILES_METADATA_KEY` participant metadata, read by
//! our own compositor (`native_display.rs`). The H.264 bitstream itself
//! carries no VUI/SPS color-primaries/matrix flags: `livekit`/`webrtc-sys`
//! (pinned versions, see #133) expose no `set_color_space()` binding and no
//! VideoToolbox `kVTCompressionPropertyKey_Color*` hook -- the encoder lives
//! inside the prebuilt libwebrtc binary with no Rust surface for this. There
//! is no pre-encoded publish path or encoded-frame transform hook to patch
//! the SPS NAL manually either. Since every real receiver in this product is
//! Petal's own compositor (no egress/recording/transcode exists), this is a
//! theoretical gap, not a live correctness bug -- closing it for real would
//! require forking/rebuilding libwebrtc itself.

use super::native_subscription::NativeSubscriptionCoordinator;
use crate::logging::EncoderWedgeActionTag;
use crate::sync_ext::MutexExt;
use crate::video_color::{self, VideoColorProfile};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
#[cfg(target_os = "macos")]
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "windows")]
use futures::StreamExt;
use livekit::options::{
    H264ProfilePreference, TrackPublishOptions, VideoCodec, VideoEncoderBackend, VideoPreset,
};
use livekit::prelude::*;
#[cfg(target_os = "macos")]
use livekit::webrtc::video_frame::native::NativeBuffer;
use livekit::webrtc::video_frame::{
    FrameMetadata, I420Buffer, VideoBuffer, VideoFrame, VideoRotation,
};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::rtp_parameters::DegradationPreference;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use tokio_util::sync::CancellationToken;

use crate::capture::{CaptureBufferPool, CapturedFrame, CapturedFramePayload};

pub(crate) const I420_BUFFER_POOL_LIMIT: usize = 3;
/// A captured window's size must stay at ONE value for this long before the
/// sender re-anchors the published size to it (one encoder recreation per
/// resize gesture). Shorter than this and a slow drag would re-create the
/// encoder mid-gesture (the churn that froze the NVIDIA MF encoder).
const REANCHOR_SETTLE_DWELL: std::time::Duration = std::time::Duration::from_millis(2000);
/// A camera's resolution is fixed for a track's lifetime, so a size mismatch is a
/// genuine anomaly rather than an in-progress resize, and dropping a few frames is
/// the right response to a one-off glitch. Past this grace it must recover instead:
/// #866 saw 2190 consecutive drops over 73s after the camera restarted at a new size
/// while the published track kept the old one. Whichever limit is hit first ends it.
const CAMERA_SIZE_MISMATCH_GRACE_FRAMES: u32 = 30;
const CAMERA_SIZE_MISMATCH_GRACE: std::time::Duration = std::time::Duration::from_secs(1);
/// At most one re-anchor per this interval (#841's lesson: an unbounded republish
/// path took a share down for 73s in the field -- do not create a second one).
const CAMERA_REANCHOR_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5);
/// After this many re-anchors inside `CAMERA_REANCHOR_FLAP_WINDOW`, stop re-anchoring
/// for the track's lifetime and settle on letterboxing, so a flapping source can never
/// drive an endless re-anchor/encoder-recreation loop.
const CAMERA_REANCHOR_MAX_PER_WINDOW: u32 = 2;
const CAMERA_REANCHOR_FLAP_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
const NATIVE_CAPTURE_FRAME_STALL_THRESHOLD_MS: f64 = 50.0;
const NATIVE_CAPTURE_FRAME_STALL_THRESHOLD: std::time::Duration =
    std::time::Duration::from_millis(50);
// Keep the warm-up threshold identical to steady state: first frames are more prone to
// scheduler/encoder warm-up delays, so three strikes in one second filters that noise
// without making a genuinely slow steady-state path harder to detect.
const NATIVE_ZERO_COPY_SLOW_FRAME_STRIKES: usize = 3;
const NATIVE_ZERO_COPY_SLOW_FRAME_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);
const NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF: std::time::Duration =
    std::time::Duration::from_secs(1);
const NATIVE_ZERO_COPY_REPROBE_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(8);
const PETAL_FORCE_CODEC_ENV: &str = "PETAL_FORCE_CODEC";
// Debug-only kill switch (see native_publish_disabled_by_env): a shipped
// build must not let the environment force the slower NV12->I420 fallback.
#[cfg(debug_assertions)]
const PETAL_DISABLE_NATIVE_PUBLISH_ENV: &str = "PETAL_DISABLE_NATIVE_PUBLISH";
const PETAL_SHARE_LADDER_ENV: &str = "PETAL_SHARE_LADDER";
static SOFTWARE_ENCODER_WARNED: AtomicBool = AtomicBool::new(false);
#[cfg(debug_assertions)]
static NATIVE_PUBLISH_ENV_WARNED: AtomicBool = AtomicBool::new(false);

type EncoderFallbackRecoveryFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One deliberately-scoped recovery action for a window publication created
/// by the post-wake capture restart. Ordinary starts and every replacement
/// publication use `EncoderPublishOrigin::Ordinary`, so a software
/// encoder cannot turn into an unbounded republish loop (#769).
pub(crate) struct PostWakeEncoderFallbackRecovery {
    delay: std::time::Duration,
    action: Box<dyn FnOnce() -> EncoderFallbackRecoveryFuture + Send>,
}

impl PostWakeEncoderFallbackRecovery {
    pub(crate) fn new(
        delay: std::time::Duration,
        action: impl FnOnce() -> EncoderFallbackRecoveryFuture + Send + 'static,
    ) -> Self {
        Self {
            delay,
            action: Box::new(action),
        }
    }

    async fn run(self) {
        tokio::time::sleep(self.delay).await;
        (self.action)().await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncoderPublishOrigin {
    Ordinary,
    PostWakeRestart,
}

/// The session-owned answer to "the encoder is wedged" (#427). The publisher
/// owns the only per-poll stats read, the session owns the share slot and the
/// republish machinery, so the publisher reports the wedge through this handle
/// and the session performs the repair. Multi-shot (unlike
/// `PostWakeEncoderFallbackRecovery`, which is a one-shot fallback) because the
/// escalation has two distinct steps and a session-side republish is awaited in
/// the background rather than inline in the stats loop.
#[derive(Clone)]
pub(crate) struct EncoderWedgeRecovery {
    request: Arc<dyn Fn(EncoderRecoveryStep) + Send + Sync>,
    /// Recovery steps this SHARE has already spent. A republication created by
    /// a recovery inherits it, so the budget survives the republish and a
    /// permanently broken encoder escalates once more and then stops instead of
    /// republishing forever (each publication would otherwise start fresh).
    steps_used: u32,
    /// #528: set only on a share pinned to the software encoder whose one
    /// hardware probe is unspent. The guard calls it once after
    /// `ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES` producing polls.
    hardware_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    /// #528: the share's producing-poll count toward that probe, shared by its
    /// publications so a quality/resize republish does not restart the window.
    hardware_probe_healthy_polls: Option<Arc<AtomicU32>>,
    /// #528: the SHARE's "exhaustion already reported" flag. Without it every
    /// republish of an exhausted share re-emits `encoder-wedge-exhausted`.
    share_exhaustion_reported: Option<Arc<AtomicBool>>,
}

impl EncoderWedgeRecovery {
    pub(crate) fn new(
        steps_used: u32,
        request: impl Fn(EncoderRecoveryStep) + Send + Sync + 'static,
    ) -> Self {
        Self {
            request: Arc::new(request),
            steps_used,
            hardware_probe: None,
            hardware_probe_healthy_polls: None,
            share_exhaustion_reported: None,
        }
    }

    pub(crate) fn with_hardware_probe(
        mut self,
        probe: Arc<dyn Fn() + Send + Sync>,
        healthy_polls: Arc<AtomicU32>,
    ) -> Self {
        self.hardware_probe = Some(probe);
        self.hardware_probe_healthy_polls = Some(healthy_polls);
        self
    }

    pub(crate) fn with_share_exhaustion_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.share_exhaustion_reported = Some(flag);
        self
    }

    pub(crate) fn has_hardware_probe(&self) -> bool {
        self.hardware_probe.is_some()
    }

    pub(crate) fn request(&self, step: EncoderRecoveryStep) {
        (self.request)(step)
    }

    pub(crate) fn steps_used(&self) -> u32 {
        self.steps_used
    }
}

struct EncoderObservation {
    implementation: String,
    power_efficient: bool,
    h264_profile: String,
    h264_fmtp: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SharedSourceKind {
    Window,
    Display,
    DisplayRegion,
}

impl SharedSourceKind {
    pub(crate) fn as_wire(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Display => "display",
            Self::DisplayRegion => "display_region",
        }
    }

    fn from_wire(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "window" => Some(Self::Window),
            "display" | "screen" => Some(Self::Display),
            "display_region" | "region" => Some(Self::DisplayRegion),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RoomConnectionError {
    #[error("room connect failed: {0}")]
    Connect(#[from] livekit::RoomError),
    #[error("invalid video publish configuration: {0}")]
    InvalidVideoConfig(String),
    #[error("video publish timed out after {0:?}")]
    PublishTimedOut(std::time::Duration),
}

/// Encoding quality tier for a published window track (SPEC.md §4.3
/// focus-weighted share cap: "only the focused shared window streams at
/// full fps/resolution; unfocused shares fall to a low-fps, lower-res
/// glanceable layer"). See `session.rs`'s `focus` module doc comment for the
/// full policy this feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareQuality {
    /// The focused share: full 30fps (#907/#383: lowered from 60 -- see
    /// `capture_fps` for why) with a resolution- and budget-based bitrate
    /// ceiling.
    Full,
    /// An unfocused, "glanceable" share: enough to read a paused screen or
    /// notice motion, not to comfortably watch video or follow fast typing.
    /// 4fps -- roughly a 7.5x frame-rate cut
    /// from `Full`, chosen to be obviously cheap without going so low the
    /// window looks broken (SPEC.md explicitly wants "glanceable", not
    /// "frozen").
    Reduced,
}

/// Capture-size cap selected for a shared window. These are maximum long-edge
/// caps only; they never upscale a smaller source.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureResolution {
    /// Match the source's native size, clamped to the H.264 guardrail.
    #[default]
    Auto,
    #[serde(rename = "p1080")]
    P1080,
    #[serde(rename = "p1440")]
    P1440,
    #[serde(rename = "uhd4k")]
    Uhd4k,
}

const CAMERA_MAX_BITRATE_BPS: u64 = 2_500_000;
const CAMERA_MAX_FRAMERATE_FPS: f64 = 30.0;
/// The camera path is the only place a caller-supplied frame rate reaches an
/// encoding, and the ceiling formula multiplies by it, so the accepted rate is
/// capped rather than trusted.
const CAMERA_CAPTURE_FPS_CAP: f64 = 60.0;
const CAMERA_MIN_BITRATE_BPS: u64 = 500_000;
const CAMERA_MAX_CEILING_BPS: u64 = 16_000_000;
/// Share-live camera ceiling (720p30-equivalent) and allocation floor (#313 / #323).
/// While any local window/display/region share is active on the room, the camera
/// ceiling caps to 2.5 Mbps (never raising a smaller camera's ceiling) and, on
/// Windows, holds a conservative 500 kbps floor so the camera stays above 15 fps
/// without starving the share.
const CAMERA_SHARE_LIVE_MAX_BITRATE_BPS: u64 = CAMERA_MAX_BITRATE_BPS;
const CAMERA_SHARE_LIVE_MIN_BITRATE_BPS: u64 = CAMERA_MIN_BITRATE_BPS;
const FULL_SIMULCAST_HALF_MIN_BITRATE_BPS: u64 = 1_250_000;
const FULL_SIMULCAST_HALF_BASE_PIXELS: u64 = 960 * 540;
const FULL_SIMULCAST_HALF_MAX_BITRATE_BPS: u64 = 6_000_000;
const FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS: f64 = 30.0;
const FULL_SIMULCAST_QUARTER_MIN_BITRATE_BPS: u64 = 400_000;
const FULL_SIMULCAST_QUARTER_MAX_BITRATE_BPS: u64 = 2_500_000;
// Keep the quarter layer useful for thumbnails and bandwidth-constrained
// receivers without spending the full interaction cadence on its smallest
// spatial rung. The half layer remains capped at 30fps; the source/full
// layer also runs at 30fps as of #907/#383 (was 60), so this quarter rung is
// now the only one below the ladder's shared 30fps cadence.
const FULL_SIMULCAST_QUARTER_MAX_FRAMERATE_FPS: f64 = 15.0;
// Top (h/f) full-share rung bitrate: pixel-scaled,
// h_bps = 0.18 bits-per-pixel-per-frame * pixels * max_framerate, clamped to
// [4, 16] Mbps before budgeting (see `budgeted_top_bitrate` below). The
// pre-2026-08-06 bucket ladder (4/8/12/18 Mbps by pixel ranges) starved
// large high-motion shares — a 1708x732 window is only 1.25MP and fell in
// the "<=1.5MP -> 4Mbps" bucket, tripping webrtc's quality scaler (high QP
// -> fps dropped to 3-18; A11 + mftprobe measured the MFT sustaining 622fps
// at that size, so the GPU was never the limit).
//
// #907: this formula was Windows-only from 2026-08-06 to 2026-09-02 behind a
// "do not change macOS" note. That note traced back to `fcbfa4f4`, a
// Windows-focused PR where the split rode along as an unrelated blast-radius
// guard — not a product decision — and the user lifted it explicitly once
// that was found. macOS now shares this exact formula instead of the old
// flat pixel-bucket table; the two platforms take one code path so they
// cannot drift apart again. On its own this formula would have made #907's
// reported incident WORSE (a 1920x1080 top rung asks 11.2 Mbps at 30fps here
// vs the old flat bucket's 8 Mbps) -- it fixes a different, real problem
// (small shares starved at a flat 4 Mbps floor). `budgeted_top_bitrate`
// below is what keeps the two rungs' COMBINED ask in check; this raw formula
// is only ever a per-layer upper bound feeding into it, never the final
// published ceiling for a simulcast share.
// 0.18 (raised from 0.13 after the live encoder-stats diagnostic): a 1215x719
// share was encoding at ~3.5-4.5Mbps with avg QP 26 and limitation=None —
// 'readable, not crisp' small text. The archive's crispness C2 verdict is
// that the bitrate ceiling is the lever for QP ("the cheap proxy for QP too
// high is simply C2's bigger bitrate ceiling"), so give the rate controller
// ~40% more headroom to spend on text sharpness.
const FULL_SIMULCAST_TOP_BITS_PER_PIXEL_FRAME_NUM: u64 = 18; // 0.18 = 18/100
const FULL_SIMULCAST_TOP_BITS_PER_PIXEL_FRAME_DEN: u64 = 100;
const FULL_SIMULCAST_TOP_MIN_BITRATE_BPS: u64 = 4_000_000;
const FULL_SIMULCAST_TOP_MAX_BITRATE_BPS: u64 = 16_000_000;
/// Keep the full-share simulcast ask aligned with the web contract: the
/// default 1080p top layer is 8 Mbps and its half-resolution lower layer is
/// 1.25 Mbps. This is a ceiling hint, not a delivery guarantee.
/// The combined ceiling hint for one full-share ladder: its source-sized top
/// rung plus every lower rung. A hint, not a delivery guarantee.
///
/// Windows is above the web-parity figure (an 8 Mbps top plus a 1.25 Mbps
/// half-resolution lower layer, i.e. 9,250,000) because that figure is what
/// capped the 1080p top rung -- not the link and not the encoder. The top
/// rung's own 0.18 bits/pixel/frame ceiling at 1920x1080/30 is 11,197,440, so
/// the parity budget was cutting *below* the rate controller's headroom on
/// every capable link. The findings that motivated the raise are Windows/MF
/// specific, and macOS keeps the parity figure so the web contract there is
/// untouched.
#[cfg(target_os = "windows")]
const FULL_SIMULCAST_TOTAL_BUDGET_BPS: u64 = 13_000_000;
#[cfg(not(target_os = "windows"))]
const FULL_SIMULCAST_TOTAL_BUDGET_BPS: u64 = 8_000_000;
/// Minimum top-layer hint when a large lower layer consumes most of the
/// combined budget. It is intentionally below the raw 4 Mbps floor because
/// the total-budget invariant is more important than layer ordering.
const FULL_SIMULCAST_TOP_BUDGETED_MIN_BITRATE_BPS: u64 = 1_500_000;
/// #409: the most the lower rungs of a full-share ladder may ask, together,
/// once their own ceilings would otherwise leave the top rung at or below one
/// of them -- as a fraction (7/16) of [`FULL_SIMULCAST_TOTAL_BUDGET_BPS`].
/// Under 1/2 so that what `budgeted_top_bitrate` leaves for the top rung
/// (at least 9/16 of the budget) is always strictly more than the lower
/// rungs' total, and therefore more than any single lower rung. On macOS's
/// 8 Mbps budget this is 3.5 Mbps for the lower rungs and 4.5 Mbps for the
/// top. See `keep_lower_rungs_below_top`.
const FULL_SIMULCAST_LOWER_RUNGS_SHARE_NUM: u64 = 7;
const FULL_SIMULCAST_LOWER_RUNGS_SHARE_DEN: u64 = 16;

/// Divisor that keeps an allocation floor from consuming the whole budget.
///
/// The congestion controller must keep room to back off, so at most this
/// fraction of a track's published `max_bitrate` is ever pinned. The camera is
/// the caller this exists for: its ceiling is derived from resolution and frame
/// rate (~0.09 bits/pixel/frame at 720p30), so one flat default would be
/// meaningless across 480p..4K and the floor has to be expressed as a fraction
/// of whatever ceiling the geometry produced.
const MIN_BITRATE_CEILING_DIVISOR: u64 = 2;
/// Top-rung asks at 1920x1080/30 that [`FULL_SIMULCAST_TOTAL_BUDGET_BPS`]
/// implies for each ladder, pinned per platform instead of derived from that
/// constant: a change to either platform's ladder must fail a fixture rather
/// than silently move the expectation along with it.
///
/// The non-Windows arms are the values macOS ships today, so a change that
/// reaches macOS fails here instead of passing with a moved expectation. Note
/// what that does NOT prove: a fixture updated in the same commit as the
/// constant it pins proves nothing at all. The macOS arms were verified against
/// the pre-raise tree, not re-derived from the new budget.
#[cfg(test)]
const EXPECTED_LEGACY_TOP_BPS: u64 = if cfg!(target_os = "windows") {
    11_125_000
} else {
    6_125_000
};
#[cfg(test)]
const EXPECTED_RAISED_TOP_BPS: u64 = if cfg!(target_os = "windows") {
    8_937_500
} else {
    3_937_500
};
/// The default ladder's adaptive rung. Windows scales the source by 2; macOS
/// keeps the three-quarter rung it ships today (see `full_share_simulcast_layers`).
/// `HighOnly` and `ReducedQ` are budgeted against the HALF rung's cost by
/// design (see the `None if high_only` arm), so that the experiment changes
/// layer count without also changing the top ceiling. On Windows that still
/// equals `EXPECTED_TWO_RUNG_TOP_BPS`, because Windows' default rung IS the
/// half rung. On macOS the default rung is three-quarter, so the two diverge.
/// Both ladders are opt-in via `PETAL_SHARE_LADDER` and are never the shipped
/// macOS default, so this divergence changes nothing a user receives -- but it
/// does mean the "equal to the normal two-rung top ceiling" intent now holds
/// only on Windows. Worth revisiting if either ladder ever ships.
#[cfg(test)]
const EXPECTED_HALF_BUDGETED_TOP_BPS: u64 = if cfg!(target_os = "windows") {
    11_197_440
} else {
    6_750_000
};
#[cfg(test)]
const EXPECTED_TWO_RUNG_LOWER_BPS: u64 = if cfg!(target_os = "windows") {
    1_250_000
} else {
    2_812_500
};
#[cfg(test)]
const EXPECTED_TWO_RUNG_LOWER_SIZE: (u32, u32) = if cfg!(target_os = "windows") {
    (960, 540)
} else {
    (1440, 810)
};
#[cfg(test)]
const EXPECTED_TWO_RUNG_TOP_BPS: u64 = if cfg!(target_os = "windows") {
    11_197_440
} else {
    5_187_500
};
/// #409: the macOS arm was 2,375,000 -- below the 5,000,000 half rung, the
/// inversion this issue removes. The lower rungs (625,000 + 5,000,000) are now
/// scaled to 7/16 of the 8 Mbps budget (388,888 + 3,111,111 = 3,499,999) and
/// the top gets the rest. Windows' budget never inverted here: unchanged.
#[cfg(test)]
const EXPECTED_4K_LEGACY_TOP_BPS: u64 = if cfg!(target_os = "windows") {
    7_375_000
} else {
    4_500_001
};
/// Measurement-only q-rung ceiling. This leaves the normal two-rung ladder
/// unchanged while testing whether the lower rung monopolizes startup budget.
const FULL_SIMULCAST_REDUCED_Q_MAX_BITRATE_BPS: u64 = 400_000;
pub const VIDEO_TOOLBOX_H264_MAX_LONG_EDGE: u32 = 4096;

/// Full-window-share simulcast layouts. `TwoRung` is the default
/// web-parity source/half-resolution ladder.
/// Do not accept `default`; silently remapping it reports the wrong ladder (#613).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullShareSimulcastLadder {
    Legacy,
    /// #613 measurement-only: `Legacy` with ONLY the bottom rung's framerate
    /// cap lifted 15->30fps. Never change any other field -- it exists to
    /// isolate bottom-rung cadence from bottom-rung size, and a second
    /// difference makes its comparison against `Legacy` uninterpretable.
    LegacyBottom30,
    Raised,
    TwoRung,
    /// One source-sized encoding. Windows' shipped full-share shape: it keeps
    /// the encoder on one resolution so a receiver that asks for the top rung
    /// gets it immediately instead of waiting for a lower-layer transition.
    HighOnly,
    /// Measurement-only two-rung ladder with a 400 kbps q ceiling.
    ReducedQ,
}

impl FullShareSimulcastLadder {
    fn from_env() -> Result<Self, RoomConnectionError> {
        match std::env::var(PETAL_SHARE_LADDER_ENV) {
            Ok(value) => Self::from_env_value(&value),
            Err(std::env::VarError::NotPresent) => Ok(Self::TwoRung),
            Err(std::env::VarError::NotUnicode(_)) => Err(RoomConnectionError::InvalidVideoConfig(
                format!("{PETAL_SHARE_LADDER_ENV} must be unset, legacy, legacy-bottom30, raised, two-rung, high-only, or reduced-q"),
            )),
        }
    }

    fn from_env_value(value: &str) -> Result<Self, RoomConnectionError> {
        match value.trim() {
            "legacy" => Ok(Self::Legacy),
            "legacy-bottom30" => Ok(Self::LegacyBottom30),
            "raised" => Ok(Self::Raised),
            "two-rung" => Ok(Self::TwoRung),
            "high-only" => Ok(Self::HighOnly),
            "reduced-q" => Ok(Self::ReducedQ),
            "default" => Err(RoomConnectionError::InvalidVideoConfig(format!(
                "{PETAL_SHARE_LADDER_ENV}=default is no longer accepted; pick legacy or two-rung explicitly"
            ))),
            _ => Err(RoomConnectionError::InvalidVideoConfig(format!(
                "unsupported {PETAL_SHARE_LADDER_ENV}={value:?}; expected unset, legacy, legacy-bottom30, raised, two-rung, high-only, or reduced-q"
            ))),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::LegacyBottom30 => "legacy-bottom30",
            Self::Raised => "raised",
            Self::TwoRung => "two-rung",
            Self::HighOnly => "high-only",
            Self::ReducedQ => "reduced-q",
        }
    }

    const fn lower_rids(self) -> &'static [&'static str] {
        match self {
            Self::Legacy | Self::LegacyBottom30 | Self::Raised => &["q", "h"],
            Self::TwoRung | Self::ReducedQ => &["q"],
            Self::HighOnly => &[],
        }
    }

    const fn top_rid(self) -> &'static str {
        match self {
            Self::Legacy | Self::LegacyBottom30 | Self::Raised => "f",
            Self::TwoRung | Self::ReducedQ | Self::HighOnly => "h",
        }
    }
}

/// Windows ships one source-sized encoding for every full share, regardless of
/// the configured ladder: the lower rungs' budget was not what the platform's
/// stutter was about, and splitting an already-tight budget across rungs left
/// the source-sized one underfunded exactly when a receiver asked for it.
/// Reading [`PETAL_SHARE_LADDER_ENV`] there could only turn an inert setting
/// into a failed publish. Keep the macOS ladder selection unchanged.
fn effective_full_share_ladder(ladder: FullShareSimulcastLadder) -> FullShareSimulcastLadder {
    #[cfg(target_os = "windows")]
    {
        let _ = ladder;
        FullShareSimulcastLadder::HighOnly
    }
    #[cfg(not(target_os = "windows"))]
    {
        ladder
    }
}

impl CaptureResolution {
    pub const fn explicit_long_edge_cap(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::P1080 => Some(1920),
            Self::P1440 => Some(2560),
            Self::Uhd4k => Some(3840),
        }
    }

    pub const fn long_edge_cap_for_native(self, native_long_edge: u32) -> u32 {
        match self.explicit_long_edge_cap() {
            Some(cap) if cap < VIDEO_TOOLBOX_H264_MAX_LONG_EDGE => cap,
            Some(_) => VIDEO_TOOLBOX_H264_MAX_LONG_EDGE,
            None if native_long_edge < VIDEO_TOOLBOX_H264_MAX_LONG_EDGE => native_long_edge,
            None => VIDEO_TOOLBOX_H264_MAX_LONG_EDGE,
        }
    }
}

/// Override for a window share's ENCODE frame rate, in frames per second.
///
/// Deliberately separate from [`ShareQuality::capture_fps`], which it does NOT
/// change. `video_encoding` derives the bitrate ceiling as
/// bits-per-pixel-per-FRAME x pixels x fps, so raising fps the obvious way
/// doubles the ask (7.4 -> ~14.7 Mbps at 1458x935) -- but the encoder's target
/// comes from `SetRates`, i.e. the allocation, which the bandwidth estimator
/// caps at the achieved ~4.6 Mbps. A bigger ceiling would therefore change the
/// number and nothing else. Overriding only the frame rate holds the budget
/// fixed, which is what isolates per-frame burst size -- the one measured thing
/// separating the MF encoder (87ms of pacer queue) from OpenH264 (3ms) at equal
/// cadence, order and frame count.
///
/// **macOS-only.** It is the only cadence source that platform has; Windows
/// resolves a cadence per share from the hover tab, so reading the variable
/// there could only compete with the user's choice.
///
/// `0` or an invalid value uses the default.
#[cfg(target_os = "macos")]
const PETAL_SHARE_ENCODE_FPS_ENV: &str = "PETAL_SHARE_ENCODE_FPS";

/// Pure so the knob is testable; returns the resolved fps and whether a
/// supplied value was ignored. A value that silently does nothing is exactly
/// the trap `PETAL_MF_SCREEN_RATE_CONTROL` set. Available on every platform so
/// the accepted vocabulary stays pinned by tests even where nothing reads it.
fn share_encode_fps_for(default: u32, raw: Option<&str>) -> (f64, bool) {
    match raw.map(str::trim) {
        None | Some("0") | Some("") => (default as f64, false),
        Some(value) => match value.parse::<u32>() {
            Ok(fps) => (fps as f64, false),
            Err(_) => (default as f64, true),
        },
    }
}

/// The encode cadence for a share the caller did not otherwise pin: the tier's
/// own [`ShareQuality::capture_fps`], overridden by
/// [`PETAL_SHARE_ENCODE_FPS_ENV`] on macOS only.
fn share_encode_fps(default: u32) -> f64 {
    #[cfg(target_os = "macos")]
    {
        let raw = std::env::var(PETAL_SHARE_ENCODE_FPS_ENV).ok();
        let (fps, ignored) = share_encode_fps_for(default, raw.as_deref());
        if ignored {
            log::warn!(
                "publisher: ignoring {PETAL_SHARE_ENCODE_FPS_ENV}={:?} (expected a positive integer frame rate; 0 uses the default); encoding at {fps} fps",
                raw.unwrap_or_default()
            );
        }
        fps
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Spelled literally rather than referencing the constant: the
        // variable is macOS-only now, and a Windows publish must not read a
        // cadence from the environment.
        f64::from(default)
    }
}

#[cfg(test)]
mod share_encode_fps_tests {
    use super::*;

    #[test]
    fn the_encode_fps_override_holds_the_default_when_it_cannot_be_used() {
        assert_eq!(share_encode_fps_for(30, None), (30.0, false));
        assert_eq!(share_encode_fps_for(30, Some("60")), (60.0, false));
        assert_eq!(share_encode_fps_for(30, Some(" 60 ")), (60.0, false));
        // 0 disables the override rather than encoding at zero fps.
        assert_eq!(share_encode_fps_for(30, Some("0")), (30.0, false));
        assert_eq!(share_encode_fps_for(4, Some("")) , (4.0, false));
        // An unparseable value must not silently read as "off" AND must not
        // become a nonsense frame rate -- it is reported.
        assert_eq!(share_encode_fps_for(30, Some("60fps")), (30.0, true));
        assert_eq!(share_encode_fps_for(30, Some("-1")), (30.0, true));
    }
}

/// Pure: the raw top-rung ask for a frame of `pixels` at `fps`, before the
/// ladder budget -- the app's own 0.18 bits/pixel/frame contract, clamped to
/// the per-layer range. Extracted so the cadence the ask is computed for is
/// testable on its own.
fn full_share_top_ask_bps(pixels: u64, fps: u32) -> u64 {
    let bps = (FULL_SIMULCAST_TOP_BITS_PER_PIXEL_FRAME_NUM
        .saturating_mul(pixels)
        .saturating_mul(u64::from(fps)))
        / FULL_SIMULCAST_TOP_BITS_PER_PIXEL_FRAME_DEN;
    bps.clamp(
        FULL_SIMULCAST_TOP_MIN_BITRATE_BPS,
        FULL_SIMULCAST_TOP_MAX_BITRATE_BPS,
    )
}

/// Macroblocks-per-second a window share may ask of the encoder: H.264
/// **Level 5.2**'s `MaxMBPS`. Levels are what a decoder declares it can carry,
/// and 5.2 is the highest one hardware decoders universally have (4K60 sits
/// exactly on its limit), so a cadence that would need 6.x is capped back
/// rather than published -- see [`share_fps_ceiling_for_geometry`].
const SHARE_MAX_MACROBLOCKS_PER_SECOND: u64 = 2_073_600;

/// Cadences the cap may land on, coarsest first. The cap never RAISES a
/// configured rate; it picks the highest of these the frame can afford, which
/// is what makes 1080p/1440p keep 120 fps (979,200 / 1,728,000 MB/s), 4K keep
/// 60 (1,944,000), and a 5K-class source -- which the capture path caps to
/// 4096x2304, i.e. 36,864 macroblocks -- drop to 30 (1,105,920), because 60
/// there needs 2,211,840 MB/s and therefore Level 6.0.
const SHARE_FPS_CADENCES: [u32; 3] = [30, 60, 120];

/// Pure: the highest cadence this published geometry may run at. `None` when
/// not even the coarsest fits, which the sizes this app publishes cannot reach.
///
/// Kept separate from any knob so the cap is a property of the frame rather
/// than of the moment: a live quality switch must compute the same ceiling the
/// initial publish did.
pub fn share_fps_ceiling_for_geometry(width: u32, height: u32) -> Option<u32> {
    // Macroblocks, 16-aligned upward, exactly as the level's MaxFS counts them.
    let macroblocks = u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16));
    SHARE_FPS_CADENCES
        .iter()
        .rev()
        .find(|fps| {
            macroblocks.saturating_mul(u64::from(**fps)) <= SHARE_MAX_MACROBLOCKS_PER_SECOND
        })
        .copied()
}

/// Returns `(fps, capped)`. Pure; the caller warns when it capped.
fn share_fps_for_geometry(width: u32, height: u32, configured_fps: f64) -> (f64, bool) {
    match share_fps_ceiling_for_geometry(width, height) {
        Some(ceiling) if configured_fps > f64::from(ceiling) => (f64::from(ceiling), true),
        _ => (configured_fps, false),
    }
}

/// The cadence a share actually publishes at: what it asked for
/// ([`ShareQuality::encode_fps`]), capped to the geometry's Level 5.2 ceiling.
///
/// The single place that decision is made, so the initial publish and a live
/// quality switch cannot disagree about what this share's cadence is -- and so
/// the bitrate ask, the encoder's own `max_framerate` and the session's push
/// gate are all derived from one number rather than three.
fn effective_share_cadence(quality: ShareQuality, width: u32, height: u32) -> f64 {
    // macOS keeps the cadence it ships today. `full_share_top_ask_bps` is the
    // pre-existing per-pixel formula extracted verbatim, so returning
    // `capture_fps()` here reproduces both the old bitrate ask and the old
    // `max_framerate` exactly. The Level 5.2 geometry cap and the
    // PETAL_SHARE_ENCODE_FPS override are Windows-side only for now.
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (width, height);
        f64::from(quality.capture_fps())
    }
    #[cfg(target_os = "windows")]
    {
        let requested = quality.encode_fps();
        let (effective, capped) = share_fps_for_geometry(width, height, requested);
        if capped {
            warn_share_fps_geometry_capped_once(width, height, requested);
        }
        effective
    }
}

/// Pure: a cadence the caller pinned -- the Windows per-share frame-rate
/// choice -- capped to the geometry's Level 5.2 ceiling. The choice is a
/// ceiling, never a raise, so applying this again to its own result (a
/// republish that inherits the old track's cadence) gives the same cadence.
fn capped_share_cadence(requested_fps: u32, width: u32, height: u32) -> u32 {
    share_fps_ceiling_for_geometry(width, height)
        .map_or(requested_fps, |ceiling| requested_fps.min(ceiling))
}

/// Pure: the live-parameter update that re-caps a share's cadence after a
/// resize, built from the sender's own readback so it covers exactly the
/// encodings it has -- including the empty RID of a single encoding. Only
/// `max_framerate` changes; each layer keeps its `max_bitrate`. A layer whose
/// readback carries no bitrate is left alone rather than written as zero.
#[cfg(target_os = "windows")]
fn reapplied_layer_parameters(
    live: Vec<livekit::prelude::PublishingLayerParameters>,
    cadence_fps: u32,
) -> Vec<livekit::prelude::PublishingLayerParameters> {
    live.into_iter()
        .filter(|layer| layer.max_bitrate > 0)
        .map(|layer| livekit::prelude::PublishingLayerParameters {
            max_framerate: f64::from(cadence_fps),
            ..layer
        })
        .collect()
}

/// The cadence a share publishes at: [`effective_share_cadence`] unless the
/// caller pinned one, in which case that pin capped to the geometry. Only the
/// Windows publish path pins a cadence; every other caller passes `None` and
/// gets exactly the tier's cadence.
fn published_share_cadence(
    quality: ShareQuality,
    width: u32,
    height: u32,
    pinned_fps: Option<u32>,
) -> f64 {
    match pinned_fps {
        None => effective_share_cadence(quality, width, height),
        Some(requested) => {
            let effective = capped_share_cadence(requested, width, height);
            if effective < requested {
                warn_share_fps_geometry_capped_once(width, height, f64::from(requested));
            }
            f64::from(effective)
        }
    }
}

/// One-shot for the whole process, not per share or per publish: the condition
/// is a property of the geometry, and `video_encoding` runs again on every
/// republish and every live quality switch, which would otherwise repeat it.
static SHARE_FPS_GEOMETRY_CAPPED_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_share_fps_geometry_capped_once(width: u32, height: u32, requested_fps: f64) {
    if SHARE_FPS_GEOMETRY_CAPPED_WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    let ceiling = share_fps_ceiling_for_geometry(width, height).unwrap_or(0);
    log::warn!(
        "publisher: capping the window share's encode cadence to {ceiling} fps at {width}x{height} (requested {requested_fps} fps): above {SHARE_MAX_MACROBLOCKS_PER_SECOND} macroblocks/s the stream needs H.264 level 6.x, which hardware decoders do not universally carry -- 4K keeps 60 fps and 1080p/1440p keep 120"
    );
}

#[cfg(test)]
mod share_fps_geometry_tests {
    use super::*;

    #[test]
    fn the_cadence_ceiling_keeps_every_published_shape_inside_level_5_2() {
        assert_eq!(share_fps_ceiling_for_geometry(1920, 1080), Some(120));
        assert_eq!(share_fps_ceiling_for_geometry(2560, 1440), Some(120));
        // Ultrawide asks 2,322,000 MB/s at 120, so it tops out at 60.
        assert_eq!(share_fps_ceiling_for_geometry(3440, 1440), Some(60));
        assert_eq!(share_fps_ceiling_for_geometry(3840, 2160), Some(60));
        // DCI 4K at 60 is EXACTLY Level 5.2's MB/s limit: allowed, no margin.
        assert_eq!(share_fps_ceiling_for_geometry(4096, 2160), Some(60));
        // A 5K-class source, which the capture path caps to 4096x2304.
        assert_eq!(share_fps_ceiling_for_geometry(4096, 2304), Some(30));
        assert_eq!(share_fps_ceiling_for_geometry(5120, 2880), Some(30));
    }

    #[test]
    fn the_cap_only_ever_lowers_a_configured_cadence() {
        assert_eq!(share_fps_for_geometry(4096, 2304, 60.0), (30.0, true));
        assert_eq!(share_fps_for_geometry(4096, 2304, 30.0), (30.0, false));
        // Below the ceiling it is untouched -- the cap must not RAISE anything.
        assert_eq!(share_fps_for_geometry(4096, 2304, 15.0), (15.0, false));
        // 4K keeps 60, but not 120 (which would need Level 6.1)...
        assert_eq!(share_fps_for_geometry(3840, 2160, 60.0), (60.0, false));
        assert_eq!(share_fps_for_geometry(3840, 2160, 120.0), (60.0, true));
        // ...and 1080p keeps 120, which is inside Level 5.1 as well.
        assert_eq!(share_fps_for_geometry(1920, 1080, 120.0), (120.0, false));
        assert_eq!(share_fps_for_geometry(1920, 1080, 144.0), (120.0, true));
    }

    #[test]
    fn a_pinned_cadence_is_a_ceiling_the_geometry_can_only_lower() {
        let full = ShareQuality::Full;
        // Below the geometry's ceiling the per-share choice is the cadence, in
        // either direction from the tier's 30.
        assert_eq!(published_share_cadence(full, 1920, 1080, Some(60)), 60.0);
        assert_eq!(published_share_cadence(full, 1920, 1080, Some(15)), 15.0);
        // 4K keeps 60; a 5K-class frame caps it to 30.
        assert_eq!(published_share_cadence(full, 3840, 2160, Some(60)), 60.0);
        assert_eq!(published_share_cadence(full, 4096, 2304, Some(60)), 30.0);
        assert_eq!(published_share_cadence(full, 5120, 2880, Some(60)), 30.0);
        assert_eq!(published_share_cadence(full, 5120, 2880, Some(15)), 15.0);
        // No pin is exactly the tier's cadence.
        for (width, height) in [(1920, 1080), (4096, 2304)] {
            assert_eq!(
                published_share_cadence(full, width, height, None),
                effective_share_cadence(full, width, height)
            );
        }

        // The encoder's rate and the ask follow the same number.
        for (width, height, pin, fps) in [
            (1920, 1080, 60, 60.0),
            (1920, 1080, 15, 15.0),
            (5120, 2880, 60, 30.0),
        ] {
            let encoding = window_publish_options_for_region(
                width,
                height,
                full,
                FullShareSimulcastLadder::HighOnly,
                false,
                false,
                Some(pin),
            )
            .video_encoding
            .expect("a window share always declares its encoding");
            assert_eq!(encoding.max_framerate, fps, "{width}x{height} pinned {pin}");
            let unbudgeted = full.video_encoding_at(width, height, fps).max_bitrate;
            assert!(
                encoding.max_bitrate <= unbudgeted,
                "{width}x{height} pinned {pin}"
            );
        }
        let pinned_15 = full.video_encoding_at(1280, 720, 15.0).max_bitrate;
        let pinned_30 = full.video_encoding_at(1280, 720, 30.0).max_bitrate;
        assert!(pinned_15 < pinned_30, "a lower ceiling asks for less");
        // Without a pin the options are the ones every other caller gets.
        let unpinned = window_publish_options_for_region(
            1920,
            1080,
            full,
            FullShareSimulcastLadder::HighOnly,
            false,
            false,
            None,
        )
        .video_encoding
        .expect("a window share always declares its encoding");
        let tier = full.video_encoding(1920, 1080);
        assert_eq!(unpinned.max_framerate, tier.max_framerate);
    }

    /// A resize re-caps the CURRENT cadence, so it can only hold or lower it:
    /// growing past 4K drops 60 to 30, and shrinking back does not restore 60.
    #[test]
    fn a_resize_ratchets_the_cadence_down_and_never_back_up() {
        // Thresholds: 4K keeps 60, DCI 4K is exactly on the limit, 5K-class is 30.
        assert_eq!(capped_share_cadence(60, 3840, 2160), 60);
        assert_eq!(capped_share_cadence(60, 4096, 2160), 60);
        assert_eq!(capped_share_cadence(60, 4096, 2304), 30);
        assert_eq!(capped_share_cadence(60, 5120, 2880), 30);

        let grown = capped_share_cadence(60, 5120, 2880);
        let shrunk_back = capped_share_cadence(grown, 1920, 1080);
        assert_eq!(shrunk_back, 30, "the ratchet never raises the cadence");
        // Lower-only: a cadence already below the ceiling is untouched.
        for (width, height) in [(1280, 720), (1920, 1080), (5120, 2880)] {
            assert_eq!(capped_share_cadence(15, width, height), 15);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_resize_update_changes_only_the_frame_rate_of_each_live_encoding() {
        use livekit::prelude::PublishingLayerParameters;
        let live = vec![
            // A single encoding reads back with an empty RID.
            PublishingLayerParameters {
                rid: String::new(),
                max_bitrate: 16_000_000,
                max_framerate: 60.0,
            },
            // No bitrate in the readback: not written back as zero.
            PublishingLayerParameters {
                rid: "q".to_string(),
                max_bitrate: 0,
                max_framerate: 60.0,
            },
        ];
        assert_eq!(
            reapplied_layer_parameters(live, 30),
            vec![PublishingLayerParameters {
                rid: String::new(),
                max_bitrate: 16_000_000,
                max_framerate: 30.0,
            }]
        );
        assert!(reapplied_layer_parameters(Vec::new(), 30).is_empty());
    }

    /// A republish passes the old track's `cadence_fps()` back in as the pin,
    /// so it must reproduce that cadence rather than drift.
    #[test]
    fn a_republish_that_inherits_the_cadence_keeps_it() {
        for (width, height) in [(1920, 1080), (3840, 2160), (4096, 2304), (5120, 2880)] {
            for requested in [15, 30, 60] {
                let first =
                    published_share_cadence(ShareQuality::Full, width, height, Some(requested))
                        .round() as u32;
                let republished =
                    published_share_cadence(ShareQuality::Full, width, height, Some(first)).round()
                        as u32;
                assert_eq!(republished, first, "{width}x{height} requested {requested}");
            }
        }
    }

    #[test]
    fn a_frame_past_4k_never_encodes_above_30fps_whatever_the_override_says() {
        // Deliberately env-independent: this is the published contract, so
        // PETAL_SHARE_ENCODE_FPS cannot walk a 5K-class frame into Level 6.x.
        for (width, height) in [(4096, 2304), (5120, 2880)] {
            let encoding = ShareQuality::Full.video_encoding(width, height);
            assert!(
                encoding.max_framerate <= 30.0,
                "{width}x{height} published at {} fps",
                encoding.max_framerate
            );
        }
    }

    #[test]
    fn the_ask_follows_the_cadence_that_will_be_encoded() {
        // Before this, the ask was always scaled by the 30fps default, so a
        // higher encode cadence at a fixed ask starved each frame. Below the
        // app's own top clamp the ask scales exactly with the cadence...
        assert_eq!(full_share_top_ask_bps(1280 * 720, 30), 4_976_640);
        assert_eq!(full_share_top_ask_bps(1280 * 720, 60), 9_953_280);
        // ...and above it the clamp holds, so 1080p60 asks the 16 Mbps clamp
        // rather than its raw 22,394,880. The ladder budget still decides how
        // much of that is published; nothing can widen it any more.
        assert_eq!(full_share_top_ask_bps(1920 * 1080, 30), 11_197_440);
        assert_eq!(full_share_top_ask_bps(1920 * 1080, 60), 16_000_000);
    }

    #[test]
    fn the_effective_cadence_is_what_the_geometry_can_afford() {
        // The default tier asks 30, which every published shape affords, so the
        // cap is inert there and the tier default is what comes out.
        assert_eq!(effective_share_cadence(ShareQuality::Full, 1920, 1080), share_encode_fps(30));
        // A 5K-class frame's ceiling is 30, so a higher configured cadence
        // cannot survive it -- this is what keeps the SPS inside Level 5.2.
        assert_eq!(effective_share_cadence(ShareQuality::Full, 4096, 2304), 30.0);
        // The reduced tier is a deliberate low-cadence mode, not a budget knob,
        // so no source moves it.
        assert_eq!(effective_share_cadence(ShareQuality::Reduced, 4096, 2304), 4.0);
        // And the cap is a ratchet on the request, never a raise.
        assert_eq!(effective_share_cadence(ShareQuality::Full, 3840, 2160), share_encode_fps(30));
    }
}
impl ShareQuality {
    pub const fn capture_fps(self) -> u32 {
        match self {
            // #907/#383: 30fps is adequate for this product's content (small
            // engineering syncs, text/UI-heavy shares) and the prior 60fps
            // top-rung target was cosmetic, not a real perceptual gap --
            // while directly inflating the top rung's bitrate ask (a large
            // share of the field-measured 10.8 Mbps two-rung ask that
            // starved the top rung, see #907). Kept at 30 rather than
            // Reduced's 4 so a focused share still feels responsive.
            Self::Full => 30,
            Self::Reduced => 4,
        }
    }

    /// The frame rate this share ASKS for, before the geometry cap:
    /// [`capture_fps`](Self::capture_fps), or the legacy source
    /// ([`share_encode_fps`]: `PETAL_SHARE_ENCODE_FPS` on macOS, the tier
    /// default elsewhere). The reduced tier is a deliberate low-cadence mode
    /// rather than a budget knob, so no source leaks into it.
    ///
    /// `effective_share_cadence` is what applies the Level 5.2 geometry cap on
    /// top of this; nothing publishes this value directly.
    fn encode_fps(self) -> f64 {
        match self {
            Self::Full => share_encode_fps(self.capture_fps()),
            Self::Reduced => self.capture_fps() as f64,
        }
    }

    fn video_encoding(self, width: u32, height: u32) -> livekit::options::VideoEncoding {
        self.video_encoding_at(width, height, effective_share_cadence(self, width, height))
    }

    /// [`video_encoding`](Self::video_encoding) at an already-resolved
    /// cadence, so a pinned per-share cadence scales the ask and sets
    /// `max_framerate` from the same number the push gate uses.
    fn video_encoding_at(
        self,
        width: u32,
        height: u32,
        effective_fps: f64,
    ) -> livekit::options::VideoEncoding {
        let pixels = u64::from(width) * u64::from(height);
        // #907: one formula on both platforms (previously Windows-only
        // behind a "do not change macOS" note that traced to an unrelated
        // Windows PR's blast-radius guard, not a product decision -- lifted
        // by explicit user sign-off). Pixel-scaled bits-per-pixel-per-frame,
        // clamped to a per-layer range; see the constants' doc comments for
        // the full history. This is a RAW per-layer ceiling only --
        // `budgeted_top_bitrate` (called from the two real call sites,
        // `window_publish_options_for_region` and `layer_parameters`) is
        // what keeps the combined two-rung ask in check -- and the cadence it
        // is scaled by is the one that will actually be encoded, resolved
        // by the caller.
        let full_bitrate = full_share_top_ask_bps(pixels, effective_fps.round() as u32);
        match self {
            Self::Full => livekit::options::VideoEncoding {
                max_bitrate: full_bitrate,
                max_framerate: effective_fps,
            },
            Self::Reduced => livekit::options::VideoEncoding {
                max_bitrate: (full_bitrate / 2).max(2_000_000),
                max_framerate: effective_fps,
            },
        }
    }

    fn layer_parameters(
        self,
        width: u32,
        height: u32,
        ladder: FullShareSimulcastLadder,
    ) -> Vec<livekit::prelude::PublishingLayerParameters> {
        let layers = full_share_simulcast_layers(width, height, ladder);
        let reduced = self == Self::Reduced;
        let mut updates = Vec::with_capacity(layers.len() + 1);
        for (rid, preset) in ladder.lower_rids().iter().zip(layers.iter()) {
            let max_bitrate = if reduced {
                (preset.encoding.max_bitrate / 2).max(FULL_SIMULCAST_QUARTER_MIN_BITRATE_BPS)
            } else {
                preset.encoding.max_bitrate
            };
            let max_bitrate = if ladder == FullShareSimulcastLadder::ReducedQ && *rid == "q" {
                max_bitrate.min(FULL_SIMULCAST_REDUCED_Q_MAX_BITRATE_BPS)
            } else {
                max_bitrate
            };
            updates.push(livekit::prelude::PublishingLayerParameters {
                rid: (*rid).to_string(),
                max_bitrate,
                max_framerate: if reduced {
                    self.capture_fps() as f64
                } else {
                    preset.encoding.max_framerate
                },
            });
        }
        // #907: this live layer-parameter update path (focus-quality
        // switches without a republish) must apply the SAME total-budget
        // clamp as the initial publish below, or a quality switch would
        // silently re-widen the top rung back to its raw, unbudgeted
        // ceiling.
        let top = self.video_encoding(width, height);
        // #409: the same lower-below-top ordering the initial publish applies.
        let mut lower_bitrates: Vec<u64> = updates.iter().map(|update| update.max_bitrate).collect();
        keep_lower_rungs_below_top(&mut lower_bitrates, top.max_bitrate);
        for (update, bitrate) in updates.iter_mut().zip(&lower_bitrates) {
            update.max_bitrate = *bitrate;
        }
        let lower_rungs_bitrate_bps: u64 = lower_bitrates.iter().sum();
        updates.push(livekit::prelude::PublishingLayerParameters {
            // A non-simulcast track receives LiveKit's single default RID
            // (`q`), even though the experiment is conceptually the HIGH
            // rung. Keep live quality updates aligned with that shape.
            rid: if ladder == FullShareSimulcastLadder::HighOnly {
                "q".to_string()
            } else {
                ladder.top_rid().to_string()
            },
            max_bitrate: budgeted_top_bitrate(top.max_bitrate, lower_rungs_bitrate_bps),
            max_framerate: top.max_framerate,
        });
        updates
    }
}

/// #907: cap the top simulcast rung's bitrate so the ladder's COMBINED ask
/// (this plus `lower_rungs_bitrate_bps`) stays inside
/// `FULL_SIMULCAST_TOTAL_BUDGET_BPS` (plus, in the worst case, the small
/// absolute floor below), rather than the two being computed fully
/// independently the way they were before this issue (2.8 + 8.0 = 10.8 Mbps
/// on a link that carried 2.6). Never raises `raw_top_bitrate_bps` -- only
/// ever reduces it, down to `FULL_SIMULCAST_TOP_BUDGETED_MIN_BITRATE_BPS` at
/// most, so a naturally small top rung (the #907-adjacent small-share case
/// this same formula was written for) is never inflated by slack in the
/// budget. This is a per-layer ceiling hint fed to LiveKit/webrtc's own
/// congestion controller, not a delivery guarantee -- a link too constrained
/// even for the budgeted total still needs the starvation guard and receiver
/// downgrade (#907 steps 2/3) to recover, and for the exact field-reported
/// case this budget's own effect is close to cosmetic -- see
/// `FULL_SIMULCAST_TOTAL_BUDGET_BPS`'s doc comment.
///
/// Deliberately does NOT also floor at "never below the largest lower rung's
/// own ceiling" -- an earlier version of this function did, and an
/// adversarial review (counselors #907) measured that this made the total
/// budget meaningless exactly when it mattered most: at 4K on the shipped
/// default `TwoRung` ladder the lower rung alone can reach
/// `FULL_SIMULCAST_HALF_MAX_BITRATE_BPS`, and that floor then forced the top
/// rung back up to match it -- doubling the total ask to 2x the intended
/// budget. A two-rung ladder with one fixed total budget cannot guarantee
/// BOTH "top never worse than a lower rung" AND "total stays inside budget"
/// once a single lower rung's own ceiling meets or exceeds the budget; this
/// function chooses to honor the total-budget invariant and accepts that, at
/// very large (4K-class) source sizes, the nominal top rung's configured
/// ceiling can end up smaller than a lower rung's. See #907's tests for the
/// exact before/after numbers this produced.
///
/// #409: that inversion is no longer published. On a 2x Retina Mac nearly
/// every ordinary window is "4K-class" in pixels, so it was the default case,
/// not an edge. Both publish paths now pass the lower rungs through
/// [`keep_lower_rungs_below_top`] first, which shrinks THEM instead of the
/// top, so both invariants hold: total inside budget, top above every lower
/// rung. This function is unchanged and still does not order rungs by itself.
fn budgeted_top_bitrate(raw_top_bitrate_bps: u64, lower_rungs_bitrate_bps: u64) -> u64 {
    let available = FULL_SIMULCAST_TOTAL_BUDGET_BPS.saturating_sub(lower_rungs_bitrate_bps);
    let floor = available.max(FULL_SIMULCAST_TOP_BUDGETED_MIN_BITRATE_BPS);
    raw_top_bitrate_bps.min(floor)
}

/// #409: scale a full-share ladder's lower-rung ceilings down, proportionally,
/// when [`budgeted_top_bitrate`] would otherwise leave the top rung's ceiling
/// at or below one of them -- the inverted ladder logged in the field at
/// Retina window sizes (`rid=q 2400x1707 6000000bps; rid=h 3200x2276
/// 2000000bps`: the lower-resolution rung had 3x the top rung's ceiling, and
/// it was the rung the sender left unfunded when bandwidth dipped, so a
/// receiver's LOW fallback landed on nothing).
///
/// The budgeted-top rule itself is unchanged: the combined ask still fits the
/// total budget, and is never raised. What changes is which side of the
/// ladder gives way once a lower rung's own ceiling meets the budget: the
/// lower rungs now shrink to at most `7/16` of the budget (and to under the
/// top rung's own raw ceiling), so the top keeps at least `9/16` and the
/// ceilings are strictly ordered by resolution for every source size.
///
/// A ladder that is already ordered is returned untouched, bit for bit: every
/// 1080p-class ladder (the web-parity fixtures), and every Windows ladder up
/// to 4K on its larger budget.
fn keep_lower_rungs_below_top(lower_bitrates_bps: &mut [u64], raw_top_bitrate_bps: u64) {
    let total: u64 = lower_bitrates_bps.iter().sum();
    let largest = lower_bitrates_bps.iter().copied().max().unwrap_or(0);
    if total == 0 || budgeted_top_bitrate(raw_top_bitrate_bps, total) > largest {
        return;
    }
    let cap = (FULL_SIMULCAST_TOTAL_BUDGET_BPS * FULL_SIMULCAST_LOWER_RUNGS_SHARE_NUM
        / FULL_SIMULCAST_LOWER_RUNGS_SHARE_DEN)
        .min(raw_top_bitrate_bps * 3 / 4);
    for bitrate in lower_bitrates_bps.iter_mut() {
        *bitrate = (u128::from(*bitrate) * u128::from(cap) / u128::from(total)) as u64;
    }
}

/// Desired RTP bitrate ceiling and optional allocation floor for the active
/// local camera track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CameraBitrateBounds {
    max_bitrate: u64,
    min_bitrate: Option<u64>,
}

/// Pure share-live camera bitrate policy (#313 / #323).
///
/// When no local window/display/region share is live (`active_window_shares == 0`),
/// the camera keeps its full `base_max_bitrate` with no share-live floor.
/// When one or more local shares are live, the ceiling caps to
/// `CAMERA_SHARE_LIVE_MAX_BITRATE_BPS` (never raising a lower-res camera's ceiling)
/// and, when `allow_floor` is true (Windows, honoring #224's product decision that
/// macOS keeps `min_bitrate = None`), clamps `requested_floor_bps` through
/// [`clamp_min_bitrate_floor`] against `MIN_BITRATE_CEILING_DIVISOR` so
/// `min_bitrate <= max_bitrate / 2` and `PETAL_CAMERA_MIN_BITRATE` overrides
/// (including `0` to disable) continue to work.
fn camera_share_live_bounds(
    base_max_bitrate: u64,
    active_window_shares: usize,
    allow_floor: bool,
    requested_floor_bps: Option<u64>,
) -> CameraBitrateBounds {
    if active_window_shares == 0 {
        return CameraBitrateBounds {
            max_bitrate: base_max_bitrate,
            min_bitrate: None,
        };
    }
    let max_bitrate = base_max_bitrate.min(CAMERA_SHARE_LIVE_MAX_BITRATE_BPS);
    let min_bitrate = if allow_floor {
        requested_floor_bps
            .filter(|&bps| bps > 0)
            .and_then(|bps| {
                clamp_min_bitrate_floor(
                    "camera-share-live",
                    bps,
                    max_bitrate,
                    MIN_BITRATE_CEILING_DIVISOR,
                )
            })
    } else {
        None
    };
    CameraBitrateBounds {
        max_bitrate,
        min_bitrate,
    }
}

fn camera_share_live_requested_floor_bps_from_raw(raw: Option<&str>) -> Option<u64> {
    match raw.map(str::trim) {
        None | Some("") => Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS),
        Some(value) => match value.parse::<u64>() {
            Ok(0) => {
                log::info!(
                    "publisher: camera-share-live min bitrate floor disabled by {PETAL_CAMERA_MIN_BITRATE_ENV}=0"
                );
                None
            }
            Ok(bps) => Some(bps),
            Err(_) => {
                log::warn!(
                    "publisher: ignoring invalid {PETAL_CAMERA_MIN_BITRATE_ENV}={value:?} (expected a non-negative integer number of bits per second; 0 disables the floor); using the {CAMERA_SHARE_LIVE_MIN_BITRATE_BPS} bps default"
                );
                Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)
            }
        },
    }
}

fn camera_share_live_requested_floor_bps() -> Option<u64> {
    startup_allocation_floor(|| {
        let raw = std::env::var(PETAL_CAMERA_MIN_BITRATE_ENV).ok();
        camera_share_live_requested_floor_bps_from_raw(raw.as_deref())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveCameraSpec {
    id: u64,
    base_max_bitrate: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CameraSharePolicyTransition {
    None,
    Engaged(CameraBitrateBounds),
    Released(CameraBitrateBounds),
}

/// Pure state machine tracking local share count and active camera spec so
/// transitions fire only on `0 -> 1` and `1 -> 0` (no churn on `1 -> 2` / `2 -> 1`).
#[derive(Debug, Clone)]
struct CameraSharePolicyState {
    active_window_shares: usize,
    active_camera: Option<ActiveCameraSpec>,
    allow_floor: bool,
    requested_floor_bps: Option<u64>,
}

impl CameraSharePolicyState {
    fn new(allow_floor: bool, requested_floor_bps: Option<u64>) -> Self {
        Self {
            active_window_shares: 0,
            active_camera: None,
            allow_floor,
            requested_floor_bps,
        }
    }

    fn active_window_shares(&self) -> usize {
        self.active_window_shares
    }

    fn has_active_window_shares(&self) -> bool {
        self.active_window_shares > 0
    }

    fn desired_bounds_for(&self, base_max_bitrate: u64) -> CameraBitrateBounds {
        camera_share_live_bounds(
            base_max_bitrate,
            self.active_window_shares,
            self.allow_floor,
            self.requested_floor_bps,
        )
    }

    fn on_window_share_started(&mut self) -> CameraSharePolicyTransition {
        let prev = self.active_window_shares;
        self.active_window_shares = self.active_window_shares.saturating_add(1);
        if prev == 0 {
            if let Some(cam) = self.active_camera {
                return CameraSharePolicyTransition::Engaged(
                    self.desired_bounds_for(cam.base_max_bitrate),
                );
            }
        }
        CameraSharePolicyTransition::None
    }

    fn on_window_share_stopped(&mut self) -> CameraSharePolicyTransition {
        if self.active_window_shares == 0 {
            return CameraSharePolicyTransition::None;
        }
        self.active_window_shares -= 1;
        if self.active_window_shares == 0 {
            if let Some(cam) = self.active_camera {
                return CameraSharePolicyTransition::Released(
                    self.desired_bounds_for(cam.base_max_bitrate),
                );
            }
        }
        CameraSharePolicyTransition::None
    }

    fn on_camera_registered(
        &mut self,
        id: u64,
        base_max_bitrate: u64,
    ) -> CameraSharePolicyTransition {
        self.active_camera = Some(ActiveCameraSpec {
            id,
            base_max_bitrate,
        });
        if self.active_window_shares > 0 {
            CameraSharePolicyTransition::Engaged(self.desired_bounds_for(base_max_bitrate))
        } else {
            CameraSharePolicyTransition::None
        }
    }

    fn on_camera_unregistered(&mut self, id: u64) -> bool {
        if self.active_camera.is_some_and(|cam| cam.id == id) {
            self.active_camera = None;
            true
        } else {
            false
        }
    }

    fn can_release_startup_floor(&self, camera_id: u64) -> bool {
        self.active_window_shares == 0
            && self.active_camera.is_some_and(|cam| cam.id == camera_id)
    }
}

/// What to do with the active camera when LiveKit auto-republishes it
/// (`RoomEvent::LocalTrackRepublished`). The SDK republishes with the track's
/// original `publish_options()`, so the new sender starts with whatever bounds
/// the camera was first published under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CameraRepublishAction {
    /// Push these bounds onto the new sender with `set_parameters`.
    Apply(CameraBitrateBounds),
    /// No share is live and the camera was published without share-live
    /// bounds, so the new sender already carries the right ceiling plus the
    /// Windows startup allocation floor (#225 / #275). Leave the floor in place
    /// and start a fresh `release_startup_min_bitrate` for it.
    RestartStartupFloorRelease(u64),
    /// Nothing to change: the republished options already match.
    Leave,
}

/// Pure decision for [`CameraShareCoexistence::on_local_video_track_republished`].
///
/// Only bounds the SDK cannot restore on its own are re-applied: share-live
/// bounds while a share is live, or base bounds when the stale options were
/// captured under share-live bounds that no longer hold. A camera published
/// with no share live keeps the startup floor its options carry, so a
/// republish cannot strip it ahead of its release task.
fn camera_republish_action(
    active_window_shares: usize,
    published_with_share_live: bool,
    startup_floor_bps: Option<u64>,
    desired: CameraBitrateBounds,
) -> CameraRepublishAction {
    if active_window_shares > 0 || published_with_share_live {
        return CameraRepublishAction::Apply(desired);
    }
    match startup_floor_bps {
        Some(floor_bps) => CameraRepublishAction::RestartStartupFloorRelease(floor_bps),
        None => CameraRepublishAction::Leave,
    }
}

/// Runs a closure that makes synchronous libwebrtc `set_parameters` FFI calls
/// (and may wait on `apply_lock`) off the caller's thread: on tokio's blocking
/// pool when a runtime is available, otherwise on a short-lived thread. Keeps
/// the room event fanout task and `PublishedTrack::drop` from stalling on the
/// signaling thread.
fn offload_camera_bounds_ffi<F>(work: F)
where
    F: FnOnce() + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            drop(handle.spawn_blocking(work));
        }
        Err(_) => {
            if let Err(error) = std::thread::Builder::new()
                .name("petal-camera-bounds".to_string())
                .spawn(work)
            {
                log::warn!("publisher: failed to spawn camera bounds apply thread: {error}");
            }
        }
    }
}

struct ActiveCameraHandle {
    spec: ActiveCameraSpec,
    track: LocalVideoTrack,
    startup_floor_cancel: Option<CancellationToken>,
    /// Whether this camera's `publish_options()` carried share-live bounds.
    /// The SDK reuses those options on `LocalTrackRepublished`.
    published_with_share_live: bool,
    /// Windows startup allocation floor in this camera's `publish_options()`
    /// and the publication's cancel token that release tasks derive from.
    startup_floor: Option<(u64, CancellationToken)>,
}

struct CameraShareState {
    policy: CameraSharePolicyState,
    active_camera: Option<ActiveCameraHandle>,
    next_camera_id: u64,
}

/// Coordinates share-live camera bitrate ceiling and allocation floor across
/// every local share and camera published on a [`RoomConnection`].
///
/// Lock ordering: always `apply_lock` before `state` when both are needed, and
/// `state` is never held across libwebrtc FFI (`set_publishing_bitrate_bounds`
/// / `clear_publishing_min_bitrate`). Re-reading `state` after acquiring
/// `apply_lock` guarantees a delayed engage can never overwrite a later release.
///
/// Every FFI apply runs through [`offload_camera_bounds_ffi`], never on an
/// async task or in `Drop`. Callers only update `state` inline; the offloaded
/// apply re-reads it under `apply_lock`, so the last apply to run always
/// reflects the latest transition however the blocking pool orders them.
struct CameraShareCoexistence {
    state: Mutex<CameraShareState>,
    apply_lock: Mutex<()>,
}

impl CameraShareCoexistence {
    fn new() -> Self {
        let allow_floor = cfg!(target_os = "windows");
        let requested_floor_bps = if allow_floor {
            camera_share_live_requested_floor_bps()
        } else {
            None
        };
        Self {
            state: Mutex::new(CameraShareState {
                policy: CameraSharePolicyState::new(allow_floor, requested_floor_bps),
                active_camera: None,
                next_camera_id: 0,
            }),
            apply_lock: Mutex::new(()),
        }
    }

    /// When a local window share is already live, apply share-live ceiling and
    /// floor directly to `publish_opts` before `publish_track` so the camera
    /// opens with the right bounds from frame 1.
    fn apply_to_publish_options(
        &self,
        publish_opts: &mut TrackPublishOptions,
        base_max_bitrate: u64,
    ) -> Option<(usize, CameraBitrateBounds)> {
        let state = self.state.lock_unpoisoned();
        if !state.policy.has_active_window_shares() {
            return None;
        }
        let bounds = state.policy.desired_bounds_for(base_max_bitrate);
        if let Some(encoding) = publish_opts.video_encoding.as_mut() {
            encoding.max_bitrate = bounds.max_bitrate;
        }
        publish_opts.min_bitrate = bounds.min_bitrate;
        Some((state.policy.active_window_shares(), bounds))
    }

    fn on_window_share_started(self: &Arc<Self>) {
        let should_apply = {
            let mut state = self.state.lock_unpoisoned();
            let transition = state.policy.on_window_share_started();
            if matches!(transition, CameraSharePolicyTransition::Engaged(_)) {
                if let Some(cam) = state.active_camera.as_mut() {
                    if let Some(token) = cam.startup_floor_cancel.take() {
                        token.cancel();
                    }
                }
                true
            } else {
                false
            }
        };
        if should_apply {
            self.schedule_apply_current_camera_bounds("window-share-started");
        }
    }

    fn on_window_share_stopped(self: &Arc<Self>) {
        let should_apply = {
            let mut state = self.state.lock_unpoisoned();
            matches!(
                state.policy.on_window_share_stopped(),
                CameraSharePolicyTransition::Released(_)
            )
        };
        if should_apply {
            self.schedule_apply_current_camera_bounds("window-share-stopped");
        }
    }

    fn register_camera(
        self: &Arc<Self>,
        track: LocalVideoTrack,
        base_max_bitrate: u64,
        published_with_share_live: bool,
        startup_floor: Option<(u64, CancellationToken)>,
    ) -> (u64, Option<CancellationToken>) {
        let (camera_id, startup_floor_cancel, needs_reconcile) = {
            let mut state = self.state.lock_unpoisoned();
            if let Some(prev) = state.active_camera.as_mut() {
                if let Some(token) = prev.startup_floor_cancel.take() {
                    token.cancel();
                }
            }
            state.next_camera_id = state.next_camera_id.saturating_add(1);
            let id = state.next_camera_id;
            let transition = state.policy.on_camera_registered(id, base_max_bitrate);
            let share_live_now = matches!(transition, CameraSharePolicyTransition::Engaged(_));
            let startup_floor_cancel = if !share_live_now && !published_with_share_live {
                startup_floor
                    .as_ref()
                    .map(|(_, parent)| parent.child_token())
            } else {
                None
            };
            state.active_camera = Some(ActiveCameraHandle {
                spec: ActiveCameraSpec {
                    id,
                    base_max_bitrate,
                },
                track,
                startup_floor_cancel: startup_floor_cancel.clone(),
                published_with_share_live,
                startup_floor,
            });
            (
                id,
                startup_floor_cancel,
                share_live_now != published_with_share_live,
            )
        };
        if needs_reconcile {
            self.schedule_apply_current_camera_bounds("camera-publish-reconcile");
        }
        (camera_id, startup_floor_cancel)
    }

    fn reconcile_camera_after_publish(
        self: &Arc<Self>,
        camera_id: u64,
        track: LocalVideoTrack,
        base_max_bitrate: u64,
        published_with_share_live: bool,
        startup_floor: Option<(u64, CancellationToken)>,
    ) -> Option<CancellationToken> {
        let (startup_floor_cancel, needs_reconcile) = {
            let mut state = self.state.lock_unpoisoned();
            if state
                .active_camera
                .as_ref()
                .is_some_and(|cam| cam.spec.id != camera_id)
            {
                return None;
            }
            if let Some(existing) = state.active_camera.as_mut() {
                if let Some(token) = existing.startup_floor_cancel.take() {
                    token.cancel();
                }
            }
            let transition = state.policy.on_camera_registered(camera_id, base_max_bitrate);
            let share_live_now = matches!(transition, CameraSharePolicyTransition::Engaged(_));
            let startup_floor_cancel = if !share_live_now && !published_with_share_live {
                startup_floor
                    .as_ref()
                    .map(|(_, parent)| parent.child_token())
            } else {
                None
            };
            state.active_camera = Some(ActiveCameraHandle {
                spec: ActiveCameraSpec {
                    id: camera_id,
                    base_max_bitrate,
                },
                track,
                startup_floor_cancel: startup_floor_cancel.clone(),
                published_with_share_live,
                startup_floor,
            });
            (
                startup_floor_cancel,
                share_live_now != published_with_share_live,
            )
        };
        if needs_reconcile {
            self.schedule_apply_current_camera_bounds("camera-republish-reconcile");
        }
        startup_floor_cancel
    }

    fn unregister_camera(&self, camera_id: u64) {
        let mut state = self.state.lock_unpoisoned();
        if state.policy.on_camera_unregistered(camera_id) {
            if let Some(mut cam) = state.active_camera.take() {
                if let Some(token) = cam.startup_floor_cancel.take() {
                    token.cancel();
                }
            }
        }
    }

    fn can_release_startup_floor(&self, camera_id: u64) -> bool {
        self.state
            .lock_unpoisoned()
            .policy
            .can_release_startup_floor(camera_id)
    }

    /// Handle a LiveKit SDK auto-republish of the active camera track
    /// (`RoomEvent::LocalTrackRepublished`) so `handle_restarted` cannot leave
    /// stale initial `publish_options()` bounds on the new sender. Blocking:
    /// call it through [`offload_camera_bounds_ffi`].
    fn on_local_video_track_republished(self: &Arc<Self>, republished_track: &LocalVideoTrack) {
        let _apply = self.apply_lock.lock_unpoisoned();
        let (active_shares, spec, action, restarted_floor_cancel) = {
            let mut guard = self.state.lock_unpoisoned();
            let state = &mut *guard;
            let active_shares = state.policy.active_window_shares();
            let Some(cam) = state.active_camera.as_mut() else {
                return;
            };
            if cam.track.name() != republished_track.name() {
                return;
            }
            let desired = state.policy.desired_bounds_for(cam.spec.base_max_bitrate);
            let action = camera_republish_action(
                active_shares,
                cam.published_with_share_live,
                cam.startup_floor.as_ref().map(|(bps, _)| *bps),
                desired,
            );
            let mut restarted_floor_cancel = None;
            match action {
                CameraRepublishAction::Apply(_) if active_shares > 0 => {
                    if let Some(token) = cam.startup_floor_cancel.take() {
                        token.cancel();
                    }
                }
                CameraRepublishAction::RestartStartupFloorRelease(_) => {
                    // The new sender carries a fresh floor; the previous
                    // release task watched the old one, so replace it.
                    if let Some(token) = cam.startup_floor_cancel.take() {
                        token.cancel();
                    }
                    let token = cam
                        .startup_floor
                        .as_ref()
                        .map(|(_, parent)| parent.child_token());
                    cam.startup_floor_cancel = token.clone();
                    restarted_floor_cancel = token;
                }
                CameraRepublishAction::Apply(_) | CameraRepublishAction::Leave => {}
            }
            (active_shares, cam.spec, action, restarted_floor_cancel)
        };
        match action {
            CameraRepublishAction::Apply(bounds) => {
                match republished_track
                    .set_publishing_bitrate_bounds(bounds.max_bitrate, bounds.min_bitrate)
                {
                    Ok(changed) => {
                        if active_shares > 0 {
                            log_camera_share_live_engaged(
                                &republished_track.name(),
                                active_shares,
                                spec.base_max_bitrate,
                                bounds,
                                changed,
                            );
                        } else if changed {
                            log_camera_share_live_released(
                                &republished_track.name(),
                                bounds,
                                changed,
                            );
                        }
                    }
                    Err(error) => {
                        log::warn!(
                            "publisher: failed to re-apply share-live camera bounds after SDK republish on track '{}': {error}",
                            republished_track.name()
                        );
                    }
                }
            }
            CameraRepublishAction::RestartStartupFloorRelease(floor_bps) => {
                let Some(cancel) = restarted_floor_cancel else {
                    return;
                };
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => {
                        log::info!(
                            "publisher: SDK republished camera '{}' with its startup allocation floor={floor_bps}bps; restarting its release",
                            republished_track.name()
                        );
                        let track = republished_track.clone();
                        let coexistence = Arc::clone(self);
                        let camera_id = spec.id;
                        drop(handle.spawn(async move {
                            release_startup_min_bitrate(
                                track,
                                floor_bps,
                                cancel,
                                Some((coexistence, camera_id)),
                            )
                            .await;
                        }));
                    }
                    Err(_) => log::warn!(
                        "publisher: no runtime to restart the camera startup floor release after SDK republish on track '{}'",
                        republished_track.name()
                    ),
                }
            }
            CameraRepublishAction::Leave => {}
        }
    }

    /// Queue an apply of the current bounds onto the active camera, off the
    /// caller's thread (see [`offload_camera_bounds_ffi`]).
    fn schedule_apply_current_camera_bounds(self: &Arc<Self>, reason: &'static str) {
        let coexistence = Arc::clone(self);
        offload_camera_bounds_ffi(move || coexistence.apply_current_camera_bounds(reason));
    }

    /// Blocking: makes libwebrtc FFI calls. Use
    /// [`Self::schedule_apply_current_camera_bounds`] from async code or `Drop`.
    fn apply_current_camera_bounds(&self, reason: &str) {
        let _apply = self.apply_lock.lock_unpoisoned();
        let target = {
            let state = self.state.lock_unpoisoned();
            let active_shares = state.policy.active_window_shares();
            state.active_camera.as_ref().map(|cam| {
                let bounds = state.policy.desired_bounds_for(cam.spec.base_max_bitrate);
                (cam.track.clone(), cam.spec, active_shares, bounds)
            })
        };
        let Some((track, spec, active_shares, bounds)) = target else {
            return;
        };
        match track.set_publishing_bitrate_bounds(bounds.max_bitrate, bounds.min_bitrate) {
            Ok(changed) => {
                if active_shares > 0 {
                    log_camera_share_live_engaged(
                        &track.name(),
                        active_shares,
                        spec.base_max_bitrate,
                        bounds,
                        changed,
                    );
                } else {
                    log_camera_share_live_released(&track.name(), bounds, changed);
                }
            }
            Err(error) => {
                log::warn!(
                    "publisher: failed to apply share-live camera bounds ({reason}) on track '{}': {error}",
                    track.name()
                );
            }
        }
    }
}

fn log_camera_share_live_engaged(
    track_name: &str,
    active_shares: usize,
    base_max_bitrate: u64,
    bounds: CameraBitrateBounds,
    changed: bool,
) {
    log::info!(
        "publisher: share-live camera cap/floor engaged: track='{track_name}' active_shares={active_shares} base_max_bitrate={base_max_bitrate}bps capped_max_bitrate={}bps min_bitrate_floor={} changed={changed}",
        bounds.max_bitrate,
        bounds
            .min_bitrate
            .map(|bps| format!("{bps}bps"))
            .unwrap_or_else(|| "none".to_string()),
    );
}

fn log_camera_share_live_released(track_name: &str, bounds: CameraBitrateBounds, changed: bool) {
    log::info!(
        "publisher: share-live camera cap/floor released: track='{track_name}' active_shares=0 restored_max_bitrate={}bps min_bitrate_floor=none changed={changed}",
        bounds.max_bitrate,
    );
}

enum TrackCoexistenceRole {
    /// Holds one active window-share slot in `CameraShareCoexistence`.
    /// Released idempotently in `unpublish` and `Drop`.
    WindowShare { released: AtomicBool },
    /// Owns camera registration `id` in `CameraShareCoexistence`.
    /// Unregistered idempotently in `unpublish` and `Drop`.
    Camera { id: u64, released: AtomicBool },
}

/// A connected room, capable of publishing zero or more independent video
/// tracks (one per shared window -- see [`RoomConnection::publish_window`]).
///
/// Split from the M0 spike's original `connect_and_publish` (which did both
/// in one call, since the spike only ever published a single track) so the
/// in-app path (`session.rs`) can share ONE room connection across multiple
/// concurrently-shared windows per SPEC.md §4.3, publishing/unpublishing
/// individual tracks as windows are toggled on/off without reconnecting.
pub struct RoomConnection<R = Arc<Room>> {
    room: R,
    /// Connect-time fanout receivers. The SDK receiver returned by
    /// `Room::connect` is the sole registration and is fanned out before the
    /// join tail starts, so neither consumer can miss an initial event
    /// (#357/#584).
    compositor_events: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>>>,
    resilience_events: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>>>,
    /// Local shared-window metadata mirrored into LiveKit participant metadata.
    /// Track publish options in livekit 0.7.49 do not carry arbitrary
    /// per-track metadata, so this small participant-level object is the
    /// reliable late-joiner path for remote headers.
    share_metadata: Mutex<ShareMetadata>,
    /// Coordinates camera bitrate ceiling + allocation floor while any local
    /// window/display/region share is active on this room (#313 / #323).
    camera_share_coexistence: Arc<CameraShareCoexistence>,
}

/// The `Room::connect` receiver is registered before the SDK can dispatch any
/// join-time event. Fan it out immediately, before any join-tail work, so the
/// compositor and resilience consumers have one ordered, zero-gap source.
/// A dropped consumer is removed on its next send; once both are gone this
/// task exits and retains no unconsumed event queue.
///
/// `coordinator` decides native subscription ownership before either consumer
/// sees the event, so no consumer has to compensate for a track the native
/// room does not own.
fn start_connect_event_fanout(
    source: tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>,
    compositor_tx: tokio::sync::mpsc::UnboundedSender<livekit::RoomEvent>,
    resilience_tx: tokio::sync::mpsc::UnboundedSender<livekit::RoomEvent>,
    coordinator: Option<Arc<NativeSubscriptionCoordinator>>,
    camera_share_coexistence: Option<Arc<CameraShareCoexistence>>,
) {
    tauri::async_runtime::spawn(fanout_connect_events(
        source,
        compositor_tx,
        resilience_tx,
        coordinator,
        camera_share_coexistence,
    ));
}

async fn fanout_connect_events(
    mut source: tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>,
    compositor_tx: tokio::sync::mpsc::UnboundedSender<livekit::RoomEvent>,
    resilience_tx: tokio::sync::mpsc::UnboundedSender<livekit::RoomEvent>,
    coordinator: Option<Arc<NativeSubscriptionCoordinator>>,
    camera_share_coexistence: Option<Arc<CameraShareCoexistence>>,
) {
    let mut compositor_tx = Some(compositor_tx);
    let mut resilience_tx = Some(resilience_tx);
    loop {
        if compositor_tx.is_none() && resilience_tx.is_none() {
            break;
        }
        // Clone the sender handles for the close futures so the selected
        // branch can clear the owned slot without borrowing it across the
        // `select!` await point.
        let compositor_closed = compositor_tx.clone();
        let resilience_closed = resilience_tx.clone();
        tokio::select! {
            event = source.recv() => {
                let Some(event) = event else {
                    break;
                };
                if let Some(coordinator) = &coordinator {
                    coordinator.observe(&event);
                }
                if let Some(coexistence) = &camera_share_coexistence {
                    if let livekit::RoomEvent::LocalTrackRepublished {
                        track: LocalTrack::Video(video_track),
                        ..
                    } = &event
                    {
                        // Blocking FFI under `apply_lock`: never run it on
                        // this loop, which would hold back `RoomEvent`
                        // delivery to the compositor and resilience tasks.
                        let coexistence = Arc::clone(coexistence);
                        let video_track = video_track.clone();
                        offload_camera_bounds_ffi(move || {
                            coexistence.on_local_video_track_republished(&video_track);
                        });
                    }
                }
                if let Some(sender) = &compositor_tx {
                    if sender.send(event.clone()).is_err() {
                        compositor_tx = None;
                    }
                }
                if let Some(sender) = &resilience_tx {
                    if sender.send(event).is_err() {
                        resilience_tx = None;
                    }
                }
            }
            _ = async move { compositor_closed.expect("guarded compositor sender").closed().await }, if compositor_tx.is_some() => {
                compositor_tx = None;
            }
            _ = async move { resilience_closed.expect("guarded resilience sender").closed().await }, if resilience_tx.is_some() => {
                resilience_tx = None;
            }
        }
    }
}

impl<R> RoomConnection<R> {
    fn with_connect_event_source(
        room: R,
        events: tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>,
    ) -> Self {
        Self::with_connect_event_source_and_coordinator(room, events, None)
    }

    fn with_connect_event_source_and_coordinator(
        room: R,
        events: tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>,
        coordinator: Option<Arc<NativeSubscriptionCoordinator>>,
    ) -> Self {
        let (compositor_tx, compositor_events) = tokio::sync::mpsc::unbounded_channel();
        let (resilience_tx, resilience_events) = tokio::sync::mpsc::unbounded_channel();
        let camera_share_coexistence = Arc::new(CameraShareCoexistence::new());
        start_connect_event_fanout(
            events,
            compositor_tx,
            resilience_tx,
            coordinator,
            Some(camera_share_coexistence.clone()),
        );
        Self {
            room,
            compositor_events: Mutex::new(Some(compositor_events)),
            resilience_events: Mutex::new(Some(resilience_events)),
            share_metadata: Mutex::new(ShareMetadata::default()),
            camera_share_coexistence,
        }
    }

    /// Take the event receiver registered during [`Room::connect`]. The app's
    /// compositor feed must consume this receiver rather than registering a
    /// new one after the join sequence, because LiveKit does not replay its
    /// initial events to late subscribers (#357).
    ///
    /// Public so the late-joiner harness can measure the same receiver the
    /// app consumes, rather than a re-registered stand-in that would not
    /// carry the connect-time events at all.
    pub fn take_compositor_events(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>> {
        self.compositor_events.lock_unpoisoned().take()
    }

    /// Take the resilience branch of the connect-time fanout. This is a
    /// one-shot ownership transfer; registering another SDK subscription here
    /// would reintroduce the join-time event gap fixed by #584.
    pub fn take_resilience_events(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>> {
        self.resilience_events.lock_unpoisoned().take()
    }

    /// Dispose of the resilience branch when a platform session does not run
    /// the resilience watcher. Keeping this explicit prevents the fanout from
    /// retaining an unconsumed unbounded queue for that room's lifetime.
    pub fn discard_resilience_events(&self) {
        drop(self.resilience_events.lock_unpoisoned().take());
    }

    /// Explicitly dispose of the connect-time event receiver for publisher-
    /// only paths that do not start a compositor feed. Without this, the
    /// unbounded receiver would retain every room event for the connection's
    /// lifetime (#357).
    pub fn discard_compositor_events(&self) {
        drop(self.compositor_events.lock_unpoisoned().take());
        self.discard_resilience_events();
    }
}

#[cfg(test)]
impl RoomConnection<()> {
    pub(crate) fn from_connect_event_source_for_test(
        events: tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>,
    ) -> Self {
        Self::with_connect_event_source((), events)
    }
}

/// One published video track fed by `push_frame`, independent lifecycle from
/// any other track published on the same [`RoomConnection`]'s room (SPEC.md
/// §4.1's "independent lifecycle" per shared window, now also true on the
/// publish side, not just capture).
pub struct PublishedTrack {
    room: Arc<Room>,
    rtc_source: NativeVideoSource,
    track: LocalVideoTrack,
    /// Published/encoded size. Kept constant while a resize is in progress
    /// (letterbox) so webrtc never re-creates the encoder; re-anchored to
    /// the real window size once it settles (~2s) — one encoder recreation
    /// per gesture.
    // #907 review finding 4: `Arc`-wrapped (not a plain `AtomicU32`/`Mutex`)
    // so the starvation-guard background task (`log_window_share_encoder_stats`)
    // can hold its OWN clone and read the CURRENT published size fresh on
    // every poll -- the same authoritative source `set_quality` below uses --
    // instead of a value snapshotted once at guard-construction time that
    // would go stale across a resize or a Full/Reduced quality flip. Every
    // existing `self.published_width`/`self.published_height` call site
    // (`.load()`, `&self.published_width` passed by reference) keeps
    // compiling unchanged via `Arc<T>`'s `Deref<Target = T>`.
    published_width: Arc<std::sync::atomic::AtomicU32>,
    published_height: Arc<std::sync::atomic::AtomicU32>,
    /// The cadence this share publishes at, already capped by the geometry's
    /// Level 5.2 ceiling. Held here rather than re-derived per consumer so a
    /// live quality switch, the encoder and the session's push gate all report
    /// the SAME number for this share.
    cadence_fps: Arc<std::sync::atomic::AtomicU32>,
    /// Frame rate the track was published at, so a reconnect republish
    /// (`republish_camera_after_reconnect`) rebuilds the identical encoding.
    /// Meaningful only for camera tracks; window shares derive their fps from
    /// `ShareQuality` and store 0.0 (unused).
    published_frame_rate: f64,
    /// (mismatched captured size, first-seen instant) while a resize has not
    /// yet settled; cleared when the captured size matches the published size.
    resize_settle: Mutex<Option<((u32, u32), std::time::Instant)>>,
    /// #866 camera size-mismatch recovery. Camera-only: window shares letterbox in
    /// `push_i420_letterboxed` and re-anchor via the session's own resize debounce.
    camera_size_recovery: Mutex<CameraSizeRecovery>,
    simulcast_ladder: FullShareSimulcastLadder,
    // #907 review finding 4: same `Arc` reasoning as `published_width` above
    // -- the starvation guard reads the CURRENT quality fresh every poll
    // rather than a stale snapshot from whenever it was constructed.
    quality: Arc<Mutex<ShareQuality>>,
    frame_seq: std::sync::atomic::AtomicU32,
    i420_pool: Mutex<I420BufferPool>,
    nv12_scratch: Mutex<Nv12Scratch>,
    native_fallback_pool: CaptureBufferPool,
    native_publish_disabled_by_env: bool,
    native_zero_copy_latch: Mutex<NativeZeroCopyLatch>,
    /// #506: spaces `capture_frame` calls so libwebrtc never drops one as
    /// "Same/old NTP timestamp". Held across the call to serialize pushes.
    source_push_spacer: Mutex<SourcePushSpacer>,
    push_drop_streak: Mutex<crate::logging::DropStreakDetector>,
    /// Frames this track's source ACCEPTED (cumulative, `source_accepted`). The #427 wedge guard
    /// reads its per-poll delta: an encoder that was handed nothing is idle,
    /// not wedged.
    frames_pushed: Arc<std::sync::atomic::AtomicU64>,
    /// Rate-limits source-boundary logs while guaranteeing a sample at least
    /// every five seconds whenever frames reach the publisher.
    last_source_boundary_log: Mutex<Option<std::time::Instant>>,
    /// Rate-limits the degenerate-frame skip warning (PETAL-DESKTOP-4Y).
    last_degenerate_skip_log: Mutex<Option<std::time::Instant>>,
    /// Rate-limits the warning for a frame the source itself dropped (#534).
    last_source_degenerate_drop_log: Mutex<Option<std::time::Instant>>,
    /// [`min_publishable_edge`] for this track's ladder, computed once.
    min_publish_edge: u32,
    /// Cancels the detached encoder diagnostics when this track is terminal.
    background_cancel: CancellationToken,
    /// Shared room-level coordinator for camera bitrate ceiling/floor while
    /// local shares are live.
    camera_share_coexistence: Arc<CameraShareCoexistence>,
    /// Idempotently releases this track's share count or camera registration on
    /// `unpublish` or `Drop`.
    coexistence_role: TrackCoexistenceRole,
    /// Windows: set once a re-anchor failed to re-apply the cadence, so the
    /// failure is logged once per share rather than on every resize.
    #[cfg(target_os = "windows")]
    geometry_reapply_warned: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PublishedFrameTiming {
    pub convert_ms: f64,
    pub capture_frame_return_ms: f64,
    /// Wall-clock age of the captured frame when it entered WebRTC's source.
    /// This catches capture-pump queueing without changing the queue policy.
    pub capture_age_ms: f64,
    /// Monotonic publisher-local frame id, useful for correlating source-stage
    /// logs with capture cadence without exposing frame content.
    pub frame_id: u32,
    /// Whether WebRTC's adapted source accepted the frame after applying its
    /// current constraints. `false` is distinct from conversion failure: the
    /// source can legally reject a frame (adaptation) that converted fine.
    pub source_accepted: bool,
}

fn capture_age_ms(capture_wall_time_us: u64) -> f64 {
    crate::time_util::now_us().saturating_sub(capture_wall_time_us) as f64 / 1_000.0
}

/// The `timestamp_us` to publish for a frame captured at
/// `capture_wall_time_us`: the frame's real capture instant.
///
/// Not zero, because libwebrtc's safe `capture_frame` substitutes
/// `SystemTime::now()` for a zero timestamp (see
/// `vendor/libwebrtc/src/native/video_source.rs`), so a zero stamp makes the
/// frame clock *the moment the frame reached the media source* -- arrival time,
/// not capture time. Every millisecond the pump-queue and convert stages spend
/// then rides in the RTP timestamp, and that timestamp is precisely the clock
/// the receiver's jitter buffer and `VideoRenderFrames` reconstruct motion from
/// (`video_render_frames.cc` reports the consequence directly, as "Frame
/// scheduled out of order"). Publishing the capture instant keeps the encoded
/// clock tied to capture cadence instead.
///
/// Both this clock and `webrtc::TimeMicros()` are microseconds since the Unix
/// epoch, so `TimestampAligner` translates the two within one clock domain --
/// intervals survive, which is the whole point.
fn share_frame_clock_us(capture_wall_time_us: u64) -> i64 {
    // Clamp rather than wrap: `timestamp_us` is `i64`, and a wrapped value would
    // become a negative -- i.e. pre-epoch -- frame clock.
    capture_wall_time_us.min(i64::MAX as u64) as i64
}

/// Minimum wall-clock gap between two `capture_frame` calls on one source (#506).
///
/// libwebrtc's `TimestampAligner::ClipTimestamp` forces each translated frame
/// time into `[previous + 1ms, webrtc::TimeMicros()]`, and the upper bound wins.
/// So a push within 1ms of the previous one is stamped "now", in the previous
/// frame's millisecond, and `VideoStreamEncoder` drops it ("Same/old NTP
/// timestamp") after the source already reported it accepted. No capture
/// timestamp can fix that, because the clip caps the output at the push instant.
/// Only the push instant itself can. The 100us margin absorbs the difference
/// between `Instant` and libwebrtc's own clock.
const SOURCE_PUSH_MIN_SPACING: std::time::Duration = std::time::Duration::from_micros(1_100);

/// Keeps pushes into one native source at least [`SOURCE_PUSH_MIN_SPACING`]
/// apart (#506). Record each call's *return* instant: the aligner reads its
/// clock inside the call, so its previous output time is no later than that.
#[derive(Debug, Default)]
struct SourcePushSpacer {
    last_return: Option<std::time::Instant>,
}

impl SourcePushSpacer {
    /// How long to wait before a push at `now`. This is zero unless the previous
    /// push returned less than the spacing ago, so the wait never accumulates
    /// and never drifts from real time.
    fn wait_before_push(&self, now: std::time::Instant) -> std::time::Duration {
        self.last_return.map_or(std::time::Duration::ZERO, |last| {
            (last + SOURCE_PUSH_MIN_SPACING).saturating_duration_since(now)
        })
    }

    fn record_return(&mut self, returned_at: std::time::Instant) {
        self.last_return = Some(returned_at);
    }
}

#[cfg(test)]
mod source_push_spacing_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A model of libwebrtc's `TimestampAligner::ClipTimestamp` (timestamp_aligner.cc)
    /// followed by `VideoStreamEncoder`'s millisecond NTP check
    /// (video_stream_encoder.cc). Times are microseconds on the aligner's clock.
    struct AlignerModel {
        prev_out_us: Option<i64>,
        prev_ntp_ms: Option<i64>,
    }

    impl AlignerModel {
        /// Returns `true` when the encoder would keep the frame.
        fn push(&mut self, filtered_us: i64, system_us: i64) -> bool {
            let mut out = filtered_us.min(system_us);
            if let Some(prev) = self.prev_out_us {
                if out < prev + 1_000 {
                    out = (prev + 1_000).min(system_us);
                }
            }
            self.prev_out_us = Some(out);
            let ntp_ms = out / 1_000;
            let kept = self.prev_ntp_ms.map_or(true, |prev| ntp_ms > prev);
            if kept {
                self.prev_ntp_ms = Some(ntp_ms);
            }
            kept
        }
    }

    /// Drives the real spacer the way `capture_to_source` does: wait, push
    /// (the aligner reads its clock at entry), then record the return.
    fn push_at(
        spacer: &mut SourcePushSpacer,
        aligner: &mut AlignerModel,
        base: Instant,
        attempt_us: u64,
        filtered_us: i64,
    ) -> (bool, Duration) {
        let attempt = base + Duration::from_micros(attempt_us);
        let wait = spacer.wait_before_push(attempt);
        let entered = attempt + wait;
        let system_us = entered.duration_since(base).as_micros() as i64;
        let kept = aligner.push(filtered_us, system_us);
        spacer.record_return(entered + Duration::from_micros(20));
        (kept, wait)
    }

    #[test]
    fn a_push_within_a_millisecond_of_the_last_is_still_encoded() {
        // 06:43:11.924 in the issue's clean log: snapshot, then a raw frame
        // whose push came 206us later. The raw frame's capture instant is
        // older than the snapshot's, so its filtered time falls behind.
        let base = Instant::now();
        let mut spacer = SourcePushSpacer::default();
        let mut aligner = AlignerModel {
            prev_out_us: None,
            prev_ntp_ms: None,
        };
        let (snapshot_kept, _) = push_at(&mut spacer, &mut aligner, base, 10_000, 10_000);
        assert!(snapshot_kept);
        let (raw_kept, wait) = push_at(&mut spacer, &mut aligner, base, 10_226, 9_000);
        assert!(
            raw_kept,
            "the second push must not land in the first one's millisecond (waited {wait:?})"
        );
        assert!(wait <= SOURCE_PUSH_MIN_SPACING);
    }

    #[test]
    fn spaced_pushes_never_wait() {
        let base = Instant::now();
        let mut spacer = SourcePushSpacer::default();
        assert_eq!(spacer.wait_before_push(base), Duration::ZERO);
        spacer.record_return(base);
        assert_eq!(
            spacer.wait_before_push(base + SOURCE_PUSH_MIN_SPACING),
            Duration::ZERO
        );
        assert_eq!(
            spacer.wait_before_push(base + Duration::from_millis(33)),
            Duration::ZERO
        );
    }

    #[test]
    fn the_wait_only_covers_the_rest_of_the_spacing() {
        let base = Instant::now();
        let mut spacer = SourcePushSpacer::default();
        spacer.record_return(base);
        assert_eq!(
            spacer.wait_before_push(base + Duration::from_micros(400)),
            SOURCE_PUSH_MIN_SPACING - Duration::from_micros(400)
        );
    }
}

#[cfg(test)]
mod share_frame_clock_tests {
    use super::*;

    #[test]
    fn the_frame_clock_is_the_capture_instant() {
        // A real-magnitude value: 2026-09-17T06:37:53Z in microseconds.
        assert_eq!(
            share_frame_clock_us(1_789_626_673_000_000),
            1_789_626_673_000_000
        );
        // A source that reports no capture instant still publishes zero, which
        // is what lets libwebrtc's own clock take over (and what the vendored
        // `TimestampAligner` fallback handles).
        assert_eq!(share_frame_clock_us(0), 0);
        // Never negative, whatever arrives.
        assert_eq!(share_frame_clock_us(u64::MAX), i64::MAX);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CameraPushVerdict {
    /// Sizes match, or recovery has engaged -- hand the frame to the normal
    /// conversion path, which letterboxes to the published size when needed.
    Push,
    /// Inside the brief grace window for a one-off anomaly.
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CameraRecoveryAction {
    Reanchor,
    Letterbox,
}

#[derive(Debug)]
struct CameraPushDecision {
    verdict: CameraPushVerdict,
    /// `Some` exactly ONCE per recovery episode, never once per frame. Carries the
    /// chosen `CameraRecoveryAction` as a closed tag, so tests read the action from
    /// here rather than from a field the shipped dispatcher would never look at.
    diagnostic: Option<crate::logging::SentryDiagnosticEvent>,
}

#[derive(Debug, Clone, Copy)]
struct CameraSizeMismatchRun {
    size: (u32, u32),
    first_seen: std::time::Instant,
    dropped: u32,
}

/// #866 camera size-mismatch recovery state. Owned by one `PublishedTrack`.
#[derive(Debug, Default)]
struct CameraSizeRecovery {
    /// The mismatched size currently being counted, when it was first seen, and how
    /// many consecutive frames have been dropped for it.
    mismatch: Option<CameraSizeMismatchRun>,
    /// True once the grace elapsed and recovery engaged; cleared when a frame finally
    /// arrives at the published size. Gates the one-per-episode diagnostic and warning.
    recovering: bool,
    /// (window start, re-anchors inside it) for the flap guard.
    reanchor_window: Option<(std::time::Instant, u32)>,
    last_reanchor_at: Option<std::time::Instant>,
    /// Sticky for the track's lifetime once the flap guard trips.
    letterbox_locked: bool,
}

/// The source's own alignment: `VideoTrackSource::InternalSource` is built as
/// `AdaptedVideoTrackSource(4)` (video_track.cpp), combined with the sink's
/// (video_adapter.h `source_resolution_alignment`). The adapter rounds the crop
/// to a multiple of `scale.denominator * alignment`, never past the input, so
/// at scale 1/1 ANY edge below 4 crops to 0 and aborts in `CropAndScale`. No
/// downscale is needed; capture sizes are even, so the real edge is 2 px.
/// Pinned to the C++ constructor by a source test.
pub(super) const ADAPTER_MIN_EDGE: u32 = 4;
const DEGENERATE_SKIP_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// Reference size to measure a ladder's rung scale-down factors on.
const MIN_EDGE_REFERENCE_SIZE: u32 = 1200;

/// PETAL-DESKTOP-4Y: the smallest width/height (px) we hand libwebrtc.
/// Below it, the adapter can size a frame to 0 and `I420Buffer::Create`
/// aborts the process. The floor is [`ADAPTER_MIN_EDGE`], raised by a
/// conservative margin for our ladder's sink alignment (2^rungs) times its
/// largest rung scale-down (`into_rtp_encodings`' ratio).
fn min_publishable_edge(ladder: FullShareSimulcastLadder) -> u32 {
    let rungs = full_share_simulcast_layers(MIN_EDGE_REFERENCE_SIZE, MIN_EDGE_REFERENCE_SIZE, ladder);
    let alignment = 1u32 << rungs.len();
    let smallest = rungs
        .iter()
        .map(|rung| rung.width.min(rung.height))
        .min()
        .unwrap_or(MIN_EDGE_REFERENCE_SIZE)
        .max(1);
    let max_scale_down = MIN_EDGE_REFERENCE_SIZE.div_ceil(smallest);
    (alignment * max_scale_down).max(ADAPTER_MIN_EDGE)
}

/// Which edge of a below-floor frame is under it, for the closed diagnostic tag.
fn degenerate_axis(
    width: u32,
    height: u32,
    min_edge: u32,
) -> crate::logging::DegenerateAxisTag {
    use crate::logging::DegenerateAxisTag;
    match (width < min_edge, height < min_edge) {
        (true, true) => DegenerateAxisTag::Both,
        (true, false) => DegenerateAxisTag::Width,
        (false, true) => DegenerateAxisTag::Height,
        (false, false) => DegenerateAxisTag::NotApplicable,
    }
}

/// The WARN line for a degenerate skip. It becomes a Sentry breadcrumb, which
/// the scrubber does not redact sizes or track names from, so it carries only
/// closed values: track kind, size buckets and the axis (PETAL-DESKTOP-4Y).
fn degenerate_skip_warning(
    track_name: &str,
    diagnostic: crate::logging::DegenerateFrameDiagnostic,
) -> String {
    let kind = if track_name.starts_with(CAMERA_TRACK_PREFIX) {
        "camera"
    } else {
        "window"
    };
    format!(
        "publisher: skipping degenerate {kind} frame ({}); holding the last frame",
        diagnostic.closed_summary()
    )
}

/// Push one frame into the source and tell a webrtc-sys Patch 8 guard drop
/// apart from an ordinary adapter rejection (both return `false`) by the
/// source's own drop counter (#534). `Err(Adapter)`: the frame never reached
/// the encoder. The counter is per source and this is its only writer (pushes
/// serialized by the spacer lock), so a rise is this frame's: pinned by
/// `the_source_drop_counter_has_a_single_serialized_writer`.
pub(super) fn capture_frame_counting_source_drops<T: AsRef<dyn VideoBuffer>>(
    source: &NativeVideoSource,
    frame: &VideoFrame<T>,
) -> Result<bool, crate::logging::DegenerateAxisTag> {
    let dropped_before = source.degenerate_frames_dropped();
    let accepted = source.capture_frame(frame);
    if source.degenerate_frames_dropped() > dropped_before {
        return Err(crate::logging::DegenerateAxisTag::Adapter);
    }
    Ok(accepted)
}

/// The closed-bucket `degenerate-frame-skipped` payload for one skip or drop.
pub(super) fn degenerate_frame_diagnostic(
    (frame_width, frame_height): (u32, u32),
    (published_width, published_height): (u32, u32),
    axis: crate::logging::DegenerateAxisTag,
) -> crate::logging::DegenerateFrameDiagnostic {
    crate::logging::DegenerateFrameDiagnostic {
        frame_geometry: camera_geometry_bucket(frame_width, frame_height),
        published_geometry: camera_geometry_bucket(published_width, published_height),
        axis,
    }
}

/// True when a frame of this size must not reach `capture_frame`.
pub(super) fn frame_below_publishable_edge(width: u32, height: u32, min_edge: u32) -> bool {
    width < min_edge || height < min_edge
}

/// Bucket a frame size for the closed diagnostic schema. No caller may send raw
/// dimensions off-device (#550), so classify before crossing that boundary.
fn camera_geometry_bucket(width: u32, height: u32) -> crate::logging::GeometryBucket {
    use crate::logging::GeometryBucket;
    if width == 0 || height == 0 {
        return GeometryBucket::Unknown;
    }
    match u64::from(width) * u64::from(height) {
        pixels if pixels < 320 * 240 => GeometryBucket::Tiny,
        pixels if pixels < 1280 * 720 => GeometryBucket::Small,
        pixels if pixels < 1920 * 1080 => GeometryBucket::Medium,
        pixels if pixels < 3840 * 2160 => GeometryBucket::Large,
        _ => GeometryBucket::VeryLarge,
    }
}

/// Decide what to do with a camera frame whose size may not match the published size,
/// re-anchoring the published size in place when that is the right answer (#866).
///
/// Returns `Drop` only inside the brief grace window for a one-off anomaly. Past that
/// the frame is ALWAYS pushed -- re-anchored to the incoming size when the cooldown and
/// flap guard allow, letterboxed to the current published size otherwise -- so a camera
/// that comes back at a new resolution can never freeze every peer indefinitely.
///
/// This owns the whole decision, including the atomic re-anchor store, precisely so a
/// unit test can drive the real thing: `PublishedTrack` holds an `Arc<Room>` and a
/// `NativeVideoSource` and cannot be constructed offline. `push_nv12` must stay a thin
/// dispatcher over this -- decision logic that leaks back up there is untested logic.
fn resolve_camera_push_size(
    recovery: &Mutex<CameraSizeRecovery>,
    published_width: &std::sync::atomic::AtomicU32,
    published_height: &std::sync::atomic::AtomicU32,
    captured: (u32, u32),
    now: std::time::Instant,
) -> CameraPushDecision {
    let published = (
        published_width.load(Ordering::Relaxed),
        published_height.load(Ordering::Relaxed),
    );
    let mut state = recovery.lock_unpoisoned();

    if captured == published {
        // Reset only the run state. The flap guard must survive a brief good patch --
        // otherwise a source that flaps through the published size clears the guard
        // every cycle and it never trips.
        state.mismatch = None;
        state.recovering = false;
        return CameraPushDecision {
            verdict: CameraPushVerdict::Push,
            diagnostic: None,
        };
    }

    // A size CHANGE restarts the grace window, but never disengages recovery already
    // under way: a camera flapping between two wrong sizes must not win back a fresh
    // 30-frame drop budget on every switch.
    let run = match state.mismatch {
        Some(run) if run.size == captured => run,
        _ => CameraSizeMismatchRun {
            size: captured,
            first_seen: now,
            dropped: 0,
        },
    };

    let within_grace = run.dropped < CAMERA_SIZE_MISMATCH_GRACE_FRAMES
        && now.duration_since(run.first_seen) < CAMERA_SIZE_MISMATCH_GRACE;
    if within_grace && !state.recovering && !state.letterbox_locked {
        state.mismatch = Some(CameraSizeMismatchRun {
            dropped: run.dropped.saturating_add(1),
            ..run
        });
        return CameraPushDecision {
            verdict: CameraPushVerdict::Drop,
            diagnostic: None,
        };
    }
    state.mismatch = Some(run);

    let cooling_down = state
        .last_reanchor_at
        .is_some_and(|last| now.duration_since(last) < CAMERA_REANCHOR_COOLDOWN);
    // A degenerate size must never become the published size: a 0-dimension
    // re-anchor makes every subsequent good frame fail letterboxing for the
    // whole cooldown and burns flap budget toward the sticky lock (#866
    // review). Letterbox to the last good size instead.
    let degenerate = captured.0 == 0 || captured.1 == 0;
    let action = if state.letterbox_locked || cooling_down || degenerate {
        CameraRecoveryAction::Letterbox
    } else {
        published_width.store(captured.0, Ordering::Relaxed);
        published_height.store(captured.1, Ordering::Relaxed);
        state.last_reanchor_at = Some(now);
        let count = match state.reanchor_window {
            Some((start, count)) if now.duration_since(start) < CAMERA_REANCHOR_FLAP_WINDOW => {
                state.reanchor_window = Some((start, count.saturating_add(1)));
                count.saturating_add(1)
            }
            _ => {
                state.reanchor_window = Some((now, 1));
                1
            }
        };
        // This re-anchor still goes through; the guard closes the NEXT one.
        if count > CAMERA_REANCHOR_MAX_PER_WINDOW {
            state.letterbox_locked = true;
        }
        CameraRecoveryAction::Reanchor
    };

    // One warning and one diagnostic per episode -- the #866 field log was 2190
    // identical warn lines, which is what made the freeze invisible in triage.
    let first_of_episode = !state.recovering;
    state.recovering = true;
    drop(state);

    if first_of_episode {
        log::warn!(
            "publisher: camera frame size {}x{} != published {}x{} past the drop grace; recovering via {action:?}",
            captured.0,
            captured.1,
            published.0,
            published.1,
        );
    }
    CameraPushDecision {
        verdict: CameraPushVerdict::Push,
        diagnostic: first_of_episode.then(|| {
            crate::logging::SentryDiagnosticEvent::CameraSizeMismatchRecovery(
                crate::logging::CameraSizeMismatchDiagnostic {
                    role: crate::logging::DiagnosticRole::Sharer,
                    direction: crate::logging::CameraDirection::Publish,
                    capture_geometry: camera_geometry_bucket(captured.0, captured.1),
                    configured_geometry: camera_geometry_bucket(published.0, published.1),
                    action: match action {
                        CameraRecoveryAction::Reanchor => {
                            crate::logging::CameraRecoveryActionTag::Reanchor
                        }
                        CameraRecoveryAction::Letterbox => {
                            crate::logging::CameraRecoveryActionTag::Letterbox
                        }
                    },
                },
            )
        }),
    }
}

/// Per-track circuit breaker for native publishing. A transient scheduler stall must not
/// pin a share to the costly copy path, but repeated stalls still protect playback.
#[derive(Debug)]
struct NativeZeroCopyLatch {
    slow_frame_times: VecDeque<std::time::Instant>,
    disabled_until: Option<std::time::Instant>,
    reprobe_backoff: std::time::Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeZeroCopyTransition {
    None,
    Disabled { fallback_for: std::time::Duration },
    ReprobeStillSlow { fallback_for: std::time::Duration },
    Reenabled,
}

impl NativeZeroCopyLatch {
    fn new() -> Self {
        Self {
            slow_frame_times: VecDeque::with_capacity(NATIVE_ZERO_COPY_SLOW_FRAME_STRIKES),
            disabled_until: None,
            reprobe_backoff: NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF,
        }
    }

    fn native_attempt_due(&self, now: std::time::Instant) -> bool {
        match self.disabled_until {
            Some(until) => now >= until,
            None => true,
        }
    }

    fn record_native_capture(
        &mut self,
        now: std::time::Instant,
        capture_frame_elapsed: std::time::Duration,
    ) -> NativeZeroCopyTransition {
        if self.disabled_until.is_some() {
            if capture_frame_elapsed > NATIVE_CAPTURE_FRAME_STALL_THRESHOLD {
                return NativeZeroCopyTransition::ReprobeStillSlow {
                    fallback_for: self.extend_reprobe_backoff(now),
                };
            }

            self.disabled_until = None;
            self.slow_frame_times.clear();
            self.reprobe_backoff = NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF;
            return NativeZeroCopyTransition::Reenabled;
        }

        if capture_frame_elapsed <= NATIVE_CAPTURE_FRAME_STALL_THRESHOLD {
            return NativeZeroCopyTransition::None;
        }

        while self.slow_frame_times.front().is_some_and(|slow_at| {
            now.duration_since(*slow_at) > NATIVE_ZERO_COPY_SLOW_FRAME_WINDOW
        }) {
            self.slow_frame_times.pop_front();
        }
        self.slow_frame_times.push_back(now);
        if self.slow_frame_times.len() < NATIVE_ZERO_COPY_SLOW_FRAME_STRIKES {
            return NativeZeroCopyTransition::None;
        }

        self.slow_frame_times.clear();
        self.disabled_until = Some(now + NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF);
        self.reprobe_backoff = NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF;
        NativeZeroCopyTransition::Disabled {
            fallback_for: NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF,
        }
    }

    fn disable_without_timing(&mut self, now: std::time::Instant) -> bool {
        if self.disabled_until.is_some() {
            return false;
        }
        self.slow_frame_times.clear();
        self.reprobe_backoff = NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF;
        self.disabled_until = Some(now + self.reprobe_backoff);
        true
    }

    fn record_native_capture_failure(
        &mut self,
        now: std::time::Instant,
    ) -> NativeZeroCopyTransition {
        if self.disabled_until.is_some() {
            return NativeZeroCopyTransition::ReprobeStillSlow {
                fallback_for: self.extend_reprobe_backoff(now),
            };
        }

        self.slow_frame_times.clear();
        self.reprobe_backoff = NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF;
        self.disabled_until = Some(now + self.reprobe_backoff);
        NativeZeroCopyTransition::Disabled {
            fallback_for: self.reprobe_backoff,
        }
    }

    fn extend_reprobe_backoff(&mut self, now: std::time::Instant) -> std::time::Duration {
        self.reprobe_backoff = self
            .reprobe_backoff
            .saturating_mul(2)
            .min(NATIVE_ZERO_COPY_REPROBE_MAX_BACKOFF);
        self.disabled_until = Some(now + self.reprobe_backoff);
        self.reprobe_backoff
    }
}

struct NativeCaptureFailure {
    reason: &'static str,
    capture_frame_elapsed: std::time::Duration,
}

struct I420BufferPool {
    width: u32,
    height: u32,
    next: usize,
    buffers: Vec<I420Buffer>,
}

impl I420BufferPool {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            next: 0,
            buffers: Vec::with_capacity(I420_BUFFER_POOL_LIMIT),
        }
    }

    fn buffer(&mut self, width: u32, height: u32) -> &mut I420Buffer {
        if self.width != width || self.height != height {
            self.width = width;
            self.height = height;
            self.next = 0;
            self.buffers.clear();
        }

        if self.buffers.len() < I420_BUFFER_POOL_LIMIT {
            self.buffers.push(I420Buffer::new(width, height));
            self.next = self.buffers.len() % I420_BUFFER_POOL_LIMIT;
            return self.buffers.last_mut().expect("just pushed I420 buffer");
        }

        let index = self.next;
        self.next = (self.next + 1) % I420_BUFFER_POOL_LIMIT;
        &mut self.buffers[index]
    }
}

impl RoomConnection<Arc<Room>> {
    /// Connect to `url` as the identity encoded in `token`. This is the one
    /// real room connection the in-app path (`session::join_room`) uses.
    ///
    /// `auto_subscribe` is `false`: [`NativeSubscriptionCoordinator`] admits
    /// audio and canonical window shares explicitly, and remote cameras stay
    /// unsubscribed because the hidden gallery bridge is their only renderer.
    /// The connect-time receiver is fanned out before any join-tail work, so
    /// early events are neither missed nor decided twice.
    pub async fn connect(url: &str, token: &str) -> Result<Self, RoomConnectionError> {
        let mut room_options = RoomOptions::default();
        room_options.auto_subscribe = false;

        let (room, events) = Room::connect(url, token, room_options).await?;
        let room = Arc::new(room);
        log::info!(
            "RoomConnection connected: room='{}' sid={}",
            room.name(),
            room.maybe_sid()
                .map(|sid| sid.to_string())
                .unwrap_or_else(|| "pending".to_string())
        );

        let coordinator = Arc::new(NativeSubscriptionCoordinator::new(room.clone()));
        coordinator.apply_snapshot();

        Ok(Self::with_connect_event_source_and_coordinator(
            room,
            events,
            Some(coordinator),
        ))
    }

    pub fn room(&self) -> Arc<Room> {
        self.room.clone()
    }

    /// Return this participant's selected palette index from the local
    /// metadata cache. Reading LiveKit's local participant metadata can race
    /// with the asynchronous metadata publish, so local echoes use this
    /// authoritative in-process value instead (#419).
    pub fn identity_palette_index(&self) -> Option<u8> {
        self.share_metadata.lock_unpoisoned().identity_palette_index
    }

    pub async fn publish_identity_palette_index(
        &self,
        palette_index: Option<u8>,
    ) -> Result<Option<u8>, livekit::RoomError> {
        let palette_index = palette_index.filter(|index| *index < 6);
        let metadata = {
            let share_metadata = self.share_metadata.lock_unpoisoned();
            let mut staged = share_metadata.clone();
            staged.identity_palette_index = palette_index;
            encode_window_metadata(&staged)
        };
        self.room.local_participant().set_metadata(metadata).await?;
        Ok(palette_index)
    }

    pub fn commit_identity_palette_index(&self, palette_index: Option<u8>) {
        self.share_metadata.lock_unpoisoned().identity_palette_index = palette_index;
    }

    pub async fn set_shared_window_title(&self, window_id: u32, title: String) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata.titles.insert(window_id, title);
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!(
                "publisher: failed to publish source-title metadata for window {window_id}: {e}"
            );
        }
    }

    pub async fn set_shared_window_capture_scale(&self, window_id: u32, scale: f64) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata.scales.insert(window_id, scale);
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!(
                "publisher: failed to publish capture-scale metadata for window {window_id}: {e}"
            );
        }
    }

    pub async fn set_shared_window_color_profile(
        &self,
        window_id: u32,
        color_profile: VideoColorProfile,
    ) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata
                .color_profiles
                .insert(window_id, color_profile);
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!(
                "publisher: failed to publish color-profile metadata for window {window_id}: {e}"
            );
        }
    }

    pub async fn set_shared_window_info(
        &self,
        window_id: u32,
        title: String,
        scale: f64,
        url: Option<String>,
        color_profile: VideoColorProfile,
        source_kind: SharedSourceKind,
        share_instance_id: Option<String>,
    ) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata.titles.insert(window_id, title);
            share_metadata.scales.insert(window_id, scale);
            match url.and_then(|u| crate::browser_url::privacy_minimized_openable_url(&u)) {
                Some(url) => {
                    share_metadata.urls.insert(window_id, url);
                }
                None => {
                    share_metadata.urls.remove(&window_id);
                }
            }
            share_metadata
                .color_profiles
                .insert(window_id, color_profile);
            share_metadata.kinds.insert(window_id, source_kind);
            if source_kind == SharedSourceKind::DisplayRegion {
                if let Some(region) = region_descriptor(window_id) {
                    share_metadata.regions.insert(window_id, region);
                }
            } else {
                share_metadata.regions.remove(&window_id);
            }
            match share_instance_id.filter(|value| !value.is_empty()) {
                Some(value) => {
                    share_metadata.share_instances.insert(window_id, value);
                }
                None => {
                    share_metadata.share_instances.remove(&window_id);
                }
            }
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!("publisher: failed to publish source metadata for window {window_id}: {e}");
        }
    }

    /// Publish source metadata for one exact local share generation. The
    /// generation is intentionally local-only; it makes a delayed clear
    /// conditional at the metadata mutation boundary (#298).
    pub async fn set_shared_window_info_for_generation(
        &self,
        window_id: u32,
        started_seq: u64,
        title: String,
        scale: f64,
        url: Option<String>,
        color_profile: VideoColorProfile,
        source_kind: SharedSourceKind,
    ) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata.titles.insert(window_id, title);
            share_metadata.generations.insert(window_id, started_seq);
            share_metadata.scales.insert(window_id, scale);
            match url.and_then(|u| crate::browser_url::privacy_minimized_openable_url(&u)) {
                Some(url) => {
                    share_metadata.urls.insert(window_id, url);
                }
                None => {
                    share_metadata.urls.remove(&window_id);
                }
            }
            share_metadata
                .color_profiles
                .insert(window_id, color_profile);
            share_metadata.kinds.insert(window_id, source_kind);
            if source_kind == SharedSourceKind::DisplayRegion {
                if let Some(region) = region_descriptor(window_id) {
                    share_metadata.regions.insert(window_id, region);
                }
            } else {
                share_metadata.regions.remove(&window_id);
            }
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!("publisher: failed to publish source metadata for window {window_id}: {e}");
        }
    }

    /// #915: publish just the `url` for one exact local share generation.
    /// Used by the macOS browser-URL refresh poller
    /// (`session/share.rs`'s `spawn_share_url_refresh`), which runs long
    /// after `set_shared_window_info_for_generation`'s initial publish
    /// (started with `url: None` -- extraction no longer runs on the
    /// share-start path). Windows' own poller
    /// (`session_stub.rs`'s `start_share_url_refresh`) is a separate,
    /// unconverted caller of `set_shared_window_info`/
    /// `set_shared_window_info_for_generation` and does NOT use this
    /// setter. Generation-checked the same way
    /// `clear_shared_window_title_for_generation` is (#298): a no-op unless
    /// `started_seq` still matches, so a poll that lands after this window
    /// id's share has already stopped (or been replaced by a newer share of
    /// the same id) can never resurrect stale metadata.
    ///
    /// Returns whether the write actually landed: `true` only when the
    /// generation matched AND the `set_metadata` signaling call succeeded.
    /// `run_url_refresh` (`session/url_refresh.rs`) uses this to decide
    /// whether it may treat the URL as sent, or must offer it again on a
    /// later successful extraction -- a dropped write (stale generation or
    /// a failed publish) must never be mistaken for a delivered one.
    pub async fn set_shared_window_url_for_generation(
        &self,
        window_id: u32,
        started_seq: u64,
        url: Option<String>,
    ) -> bool {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            if !stage_shared_window_url(&mut share_metadata, window_id, started_seq, url) {
                return false;
            }
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!("publisher: failed to publish url metadata for window {window_id}: {e}");
            return false;
        }
        true
    }

    /// Publish the sharer-chosen remote-control mode for one window, so the
    /// receiver header can display it read-only. Host-side policy only; it
    /// never changes the controller replay wire.
    pub async fn set_shared_control_mode(
        &self,
        window_id: u32,
        mode: crate::remote_control_core::RemoteControlMode,
    ) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata.control_modes.insert(window_id, mode);
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!("publisher: failed to publish control mode for window {window_id}: {e}");
        }
    }

    /// Publish whether one shared window may be remote-controlled, so remote
    /// receivers can hide the affordance instead of offering a button that
    /// will be refused. Discoverability only -- the authorization itself is
    /// re-checked host-side on every input packet.
    pub async fn set_shared_remote_control_allowed(&self, window_id: u32, allowed: bool) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata
                .remote_control_allowed
                .insert(window_id, allowed);
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!(
                "publisher: failed to publish remote-control permission for window {window_id}: {e}"
            );
        }
    }

    /// Set or remove (`None`) this participant's `plugins[<plugin_id>]`
    /// advertisement, merging non-destructively with the rest of
    /// `ShareMetadata` via `encode_window_metadata`. The caller
    /// (`plugins::bus::plugin_set_state`) has validated the entry's shape;
    /// this enforces the total budget so the metadata blob stays small.
    pub async fn set_plugin_metadata_entry(
        &self,
        plugin_id: &str,
        entry: Option<serde_json::Value>,
    ) -> Result<(), String> {
        const TOTAL_BUDGET_BYTES: usize = crate::plugins::bus::PLUGINS_TOTAL_BYTES;
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            let mut next = share_metadata.plugins.clone();
            match entry {
                Some(value) => {
                    next.insert(plugin_id.to_string(), value);
                }
                None => {
                    next.remove(plugin_id);
                }
            }
            let bytes = serde_json::Value::Object(next.clone()).to_string().len();
            if bytes > TOTAL_BUDGET_BYTES {
                return Err(format!(
                    "plugins metadata would be {bytes} bytes; the limit is {TOTAL_BUDGET_BYTES}"
                ));
            }
            share_metadata.plugins = next;
            encode_window_metadata(&share_metadata)
        };
        self.room
            .local_participant()
            .set_metadata(metadata)
            .await
            .map_err(|e| format!("failed to publish plugin metadata: {e}"))
    }

    /// Publish `petalWindowZOrder` (#875): the sharer's currently-shared
    /// window ids, front-to-back. Merges non-destructively with the rest of
    /// `ShareMetadata` via `encode_window_metadata`, and republishes only
    /// when the order actually changed -- `stage_shared_window_order` does
    /// the comparison so an unrelated reshuffle of unshared windows (or a
    /// repeated identical poll) never triggers a `set_metadata` round trip.
    /// Returns whether it actually published (useful for tests/logging; the
    /// caller does not need to react to it).
    pub async fn set_shared_window_order(&self, order: Vec<u32>) -> bool {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            if stage_shared_window_order(&mut share_metadata, order).is_none() {
                return false;
            }
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!("publisher: failed to publish window z-order metadata: {e}");
        }
        true
    }

    pub async fn clear_shared_window_title(&self, window_id: u32) {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            share_metadata.titles.remove(&window_id);
            share_metadata.generations.remove(&window_id);
            share_metadata.scales.remove(&window_id);
            share_metadata.urls.remove(&window_id);
            share_metadata.color_profiles.remove(&window_id);
            share_metadata.kinds.remove(&window_id);
            share_metadata.share_instances.remove(&window_id);
            share_metadata.regions.remove(&window_id);
            encode_window_metadata(&share_metadata)
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!(
                "publisher: failed to clear source-title metadata for window {window_id}: {e}"
            );
        }
    }

    /// Clear source metadata only while the exact stopped share generation
    /// still owns it. The match and removal happen before the signaling await,
    /// so a re-share cannot be erased by a delayed older stop (#298).
    pub async fn clear_shared_window_title_for_generation(
        &self,
        window_id: u32,
        started_seq: u64,
    ) -> bool {
        let metadata = {
            let mut share_metadata = self.share_metadata.lock_unpoisoned();
            if clear_share_metadata_for_generation(&mut share_metadata, window_id, started_seq) {
                Some(encode_window_metadata(&share_metadata))
            } else {
                None
            }
        };
        let Some(metadata) = metadata else {
            return false;
        };
        if let Err(e) = self.room.local_participant().set_metadata(metadata).await {
            log::warn!(
                "publisher: failed to clear source-title metadata for window {window_id}: {e}"
            );
        }
        true
    }

    /// Publish a new video track (H.264/VideoToolbox by default; codec may be
    /// temporarily overridden by `PETAL_FORCE_CODEC` for issue #184 readback)
    /// at `width`x`height` for one shared window, at `Full` quality. Frames
    /// are pushed via `PublishedTrack::push_frame`. Multiple calls on the
    /// same `RoomConnection` publish multiple independent tracks on the one room
    /// connection.
    pub async fn publish_window(
        &self,
        width: u32,
        height: u32,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        self.publish_window_at(width, height, ShareQuality::Full, None)
            .await
    }

    /// Same as `publish_window`, but at an explicit `ShareQuality` tier --
    /// used both for the initial publish (always `Full`, see `session.rs`'s
    /// focus policy -- a newly shared window starts focused) and for
    /// `PublishedTrack::republish_at` when a share's focus state changes.
    ///
    /// `window_id`, when given, is encoded directly into the LiveKit track
    /// NAME (see `track_name_for_window` below) -- SPEC.md §4.1/§4.4's
    /// requirement that the source `CGWindowID` "travel as stream metadata
    /// end-to-end, so a receiver knows 'this stream is App X's window'."
    /// `TrackPublishOptions` has no free-form per-track metadata field in
    /// this SDK version (checked: `room/options.rs`'s `TrackPublishOptions`
    /// has no `metadata` member), so the track name is the one piece of
    /// identifying string LiveKit already threads from publish through to
    /// `RemoteVideoTrack::name()` on every subscriber -- reusing it avoids a
    /// second, redundant metadata channel just for this one integer.
    pub async fn publish_window_at(
        &self,
        width: u32,
        height: u32,
        quality: ShareQuality,
        window_id: Option<u32>,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        self.publish_window_at_with_encoder_context(
            width,
            height,
            quality,
            window_id,
            EncoderPublishOrigin::Ordinary,
            None,
            None,
            false,
            None,
        )
        .await
    }

    /// [#427] [`publish_window_at`](Self::publish_window_at) with the session's
    /// wedge-recovery action attached, and optionally forced onto the software
    /// H.264 encoder. The session passes `force_software_encoder = true` only
    /// for the escalation step after a recreate attempt failed to restore
    /// encoder output; every ordinary caller keeps the platform default, and a
    /// `None` action (the camera path, test publishes) simply logs the wedge.
    pub(crate) async fn publish_window_at_with_recovery_context(
        &self,
        width: u32,
        height: u32,
        quality: ShareQuality,
        window_id: Option<u32>,
        recovery: Option<EncoderWedgeRecovery>,
        force_software_encoder: bool,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        self.publish_window_at_with_encoder_context(
            width,
            height,
            quality,
            window_id,
            EncoderPublishOrigin::Ordinary,
            None,
            recovery,
            force_software_encoder,
            None,
        )
        .await
    }

    /// Windows: [`publish_window_at`](Self::publish_window_at) with the
    /// share's own frame-rate ceiling (the per-share choice, or the old track's
    /// cadence on a republish). The published cadence is that ceiling capped to
    /// the geometry's Level 5.2 limit, and the encoder's `max_framerate`, the
    /// bitrate ask and [`PublishedTrack::cadence_fps`] all use it.
    ///
    /// `recovery` is the share's wedge-recovery action and
    /// `force_software_encoder` the step-2 software fallback, exactly as in
    /// [`publish_window_at_with_recovery_context`](Self::publish_window_at_with_recovery_context)
    /// (#525: Windows shares were published with neither).
    #[cfg(target_os = "windows")]
    pub(crate) async fn publish_window_at_cadence(
        &self,
        width: u32,
        height: u32,
        quality: ShareQuality,
        window_id: Option<u32>,
        cadence_fps: u32,
        recovery: Option<EncoderWedgeRecovery>,
        force_software_encoder: bool,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        self.publish_window_at_with_encoder_context(
            width,
            height,
            quality,
            window_id,
            EncoderPublishOrigin::Ordinary,
            None,
            recovery,
            force_software_encoder,
            Some(cadence_fps),
        )
        .await
    }

    /// Publish the replacement created specifically by the system-wake
    /// capture refresh. This is the only entry point allowed to attach a
    /// software-encoder recovery action (#769).
    pub(crate) async fn publish_window_at_after_wake(
        &self,
        width: u32,
        height: u32,
        quality: ShareQuality,
        window_id: u32,
        recovery: PostWakeEncoderFallbackRecovery,
        encoder_wedge_recovery: Option<EncoderWedgeRecovery>,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        self.publish_window_at_with_encoder_context(
            width,
            height,
            quality,
            Some(window_id),
            EncoderPublishOrigin::PostWakeRestart,
            Some(recovery),
            encoder_wedge_recovery,
            false,
            None,
        )
        .await
    }

    /// `pinned_cadence_fps` is `None` for every caller except
    /// [`publish_window_at_cadence`](Self::publish_window_at_cadence), and
    /// `None` publishes exactly the tier's cadence.
    async fn publish_window_at_with_encoder_context(
        &self,
        width: u32,
        height: u32,
        quality: ShareQuality,
        window_id: Option<u32>,
        encoder_origin: EncoderPublishOrigin,
        encoder_recovery: Option<PostWakeEncoderFallbackRecovery>,
        encoder_wedge_recovery: Option<EncoderWedgeRecovery>,
        force_software_encoder: bool,
        pinned_cadence_fps: Option<u32>,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        validate_video_toolbox_h264_size(width, height)?;
        // Resolve once per publication. The same value stays with the track
        // for later quality-only updates even if the process environment is
        // changed before a focus transition.
        let configured_ladder = FullShareSimulcastLadder::from_env()?;
        let simulcast_ladder = effective_full_share_ladder(configured_ladder);
        let rtc_source = NativeVideoSource::new(VideoResolution { width, height }, true);
        let track_name = match window_id {
            Some(id) => track_name_for_window(id),
            None => "petal-window-capture".to_string(),
        };
        let track = LocalVideoTrack::create_video_track(
            &track_name,
            RtcVideoSource::Native(rtc_source.clone()),
        );

        let is_display_region = window_id.and_then(crate::region_window::resolve).is_some();
        let publish_opts = window_publish_options_for_region(
            width,
            height,
            quality,
            simulcast_ladder,
            is_display_region,
            force_software_encoder,
            pinned_cadence_fps,
        );
        let publish_codec = publish_opts.video_codec;
        let requested_encoder = publish_opts.video_encoder;
        // Captured before `publish_track` consumes `publish_opts`; the startup
        // allocation floor's release task below needs the applied value.
        let startup_floor_bps = publish_opts.min_bitrate;
        let simulcast_ladder_log =
            full_share_ladder_log(simulcast_ladder, width, height, &publish_opts);

        let publication = self
            .room
            .local_participant()
            .publish_track(LocalTrack::Video(track.clone()), publish_opts)
            .await?;

        self.camera_share_coexistence.on_window_share_started();

        log::info!("publisher: full-share simulcast {simulcast_ladder_log}");

        // The publication SID is the SFU's own handle for the track (assigned
        // in the AddTrackRequest response). Logging it lets a failing
        // announcement be cross-referenced against SFU-side logs: if the
        // track never appears in other participants' TrackPublished events
        // (observed on macOS 26 x86_64 VM: mic announced, window track never
        // broadcast) the SFU's handling of this specific SID is the next
        // place to look.
        log::info!(
            "Published video track '{}' sid={} {}x{} ({:?}, requested encoder: {:?}, quality: {:?})",
            track_name,
            publication.sid(),
            width,
            height,
            publish_codec,
            requested_encoder,
            quality
        );

        let background_cancel = CancellationToken::new();
        // Background task: log the actual negotiated encoder implementation
        // once stats are available, so we *confirm* VideoToolbox rather than
        // assume the preference took effect (see module doc comment).
        {
            let track_for_stats = track.clone();
            let cancel = background_cancel.clone();
            tokio::spawn(async move {
                log_encoder_once(track_for_stats, encoder_origin, encoder_recovery, cancel).await;
            });
        }
        // #373: encoder/packetize stages and pub RTT while this window is
        // remotely controlled. After publish: the sender transformer exists.
        if let Some(window_id) = window_id {
            crate::rc_host_send_timing::spawn_for_window_track(&track, window_id, background_cancel.clone());
        }
        // #907 review finding 4/6: shared (not per-task-snapshotted) state so
        // the starvation guard below and `PublishedTrack::set_quality` always
        // agree on the CURRENT quality/size -- see the struct field doc
        // comments for why these are `Arc`-wrapped.
        let published_width = Arc::new(std::sync::atomic::AtomicU32::new(width));
        let published_height = Arc::new(std::sync::atomic::AtomicU32::new(height));
        let shared_quality = Arc::new(Mutex::new(quality));
        let frames_pushed = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // The cadence this share publishes at, already capped by
        // `video_encoding`'s geometry ceiling. Held rather than re-derived per
        // consumer so a live quality switch, the encoder and the session's push
        // gate report the SAME number.
        let shared_cadence = Arc::new(std::sync::atomic::AtomicU32::new(
            published_share_cadence(quality, width, height, pinned_cadence_fps).round() as u32,
        ));

        // Background task: periodically log the window share's ACTUAL encoder
        // output per simulcast layer (target bitrate, encoded resolution, fps,
        // average QP, quality-limitation reason). Text fuzz on the receiver
        // that survives a 1:1 window is almost always the encoder being
        // rate-limited/downscaled/QP-limited on the HOST; these numbers make
        // that visible instead of inferred. Also drives the #907 top-rung
        // starvation guard -- see that function's doc comment.
        {
            let track_for_stats = track.clone();
            let quality_for_stats = shared_quality.clone();
            let width_for_stats = published_width.clone();
            let height_for_stats = published_height.clone();
            let encoder_wedge_recovery_for_stats = encoder_wedge_recovery.clone();
            let frames_pushed_for_stats = frames_pushed.clone();
            let cancel = background_cancel.clone();
            tokio::spawn(async move {
                log_window_share_encoder_stats(
                    track_for_stats,
                    frames_pushed_for_stats,
                    quality_for_stats,
                    width_for_stats,
                    height_for_stats,
                    simulcast_ladder,
                    encoder_wedge_recovery_for_stats,
                    cancel,
                )
                .await;
            });
        }

        // The publish-time allocation floor must not stay pinned: see
        // `release_startup_min_bitrate` for why it exists and how it is
        // released. `publish_opts.min_bitrate` is the value actually applied:
        // clamped to the share's ceiling, and always `None` off Windows.
        if let Some(floor_bps) = startup_floor_bps {
            let track_for_floor = track.clone();
            let cancel = background_cancel.clone();
            tokio::spawn(async move {
                release_startup_min_bitrate(track_for_floor, floor_bps, cancel, None).await;
            });
        }

        Ok(PublishedTrack {
            room: self.room.clone(),
            rtc_source,
            track,
            published_width,
            published_height,
            cadence_fps: shared_cadence,
            published_frame_rate: 0.0, // window shares derive fps from ShareQuality
            resize_settle: Mutex::new(None),
            camera_size_recovery: Mutex::new(CameraSizeRecovery::default()),
            simulcast_ladder,
            quality: shared_quality,
            frame_seq: std::sync::atomic::AtomicU32::new(0),
            i420_pool: Mutex::new(I420BufferPool::new(width, height)),
            nv12_scratch: Mutex::new(Nv12Scratch::default()),
            native_fallback_pool: Arc::new(Mutex::new(Vec::new())),
            native_publish_disabled_by_env: native_publish_disabled_by_env(),
            native_zero_copy_latch: Mutex::new(NativeZeroCopyLatch::new()),
            source_push_spacer: Mutex::new(SourcePushSpacer::default()),
            push_drop_streak: Mutex::new(crate::logging::DropStreakDetector::default()),
            frames_pushed,
            last_source_boundary_log: Mutex::new(None),
            last_degenerate_skip_log: Mutex::new(None),
            last_source_degenerate_drop_log: Mutex::new(None),
            min_publish_edge: min_publishable_edge(simulcast_ladder),
            background_cancel,
            camera_share_coexistence: self.camera_share_coexistence.clone(),
            coexistence_role: TrackCoexistenceRole::WindowShare {
                released: AtomicBool::new(false),
            },
            #[cfg(target_os = "windows")]
            geometry_reapply_warned: AtomicBool::new(false),
        })
    }

    /// Publish the local WEBCAM as `petal-camera-<identity-slug>` --
    /// H.264/VideoToolbox like window shares (the native
    /// compositor only renders Native-decoding streams, and the web client
    /// forces H.264 for the same reason), `TrackSource::Camera`, no
    /// simulcast, a fixed webcam tier below `ShareQuality::Full` (a face
    /// doesn't need a screenshare's 4 Mbps). Frames are pushed via
    /// [`PublishedTrack::push_nv12`] (AVFoundation delivers NV12, not BGRA).
    pub async fn publish_camera(
        &self,
        width: u32,
        height: u32,
        frame_rate: f64,
        identity: &str,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        let rtc_source = camera_video_source(width, height);
        let track_name = camera_track_name(identity);
        let track = LocalVideoTrack::create_video_track(
            &track_name,
            RtcVideoSource::Native(rtc_source.clone()),
        );

        let mut publish_opts = camera_publish_options(width, height, frame_rate);
        let base_max_bitrate = publish_opts
            .video_encoding
            .as_ref()
            .map(|encoding| encoding.max_bitrate)
            .unwrap_or(CAMERA_MAX_BITRATE_BPS);
        let share_live_initial = self
            .camera_share_coexistence
            .apply_to_publish_options(&mut publish_opts, base_max_bitrate);
        let requested_encoder = publish_opts.video_encoder;
        // Captured before `publish_track` consumes `publish_opts`; when no
        // share is live, the startup allocation floor's release task below
        // needs the applied value.
        let applied_min_bitrate = publish_opts.min_bitrate;
        let startup_floor_bps = if share_live_initial.is_some() {
            None
        } else {
            applied_min_bitrate
        };
        let degradation_preference = publish_opts.degradation_preference;
        let configured_bitrate = publish_opts
            .video_encoding
            .as_ref()
            .map(|encoding| encoding.max_bitrate);
        let configured_framerate = publish_opts
            .video_encoding
            .as_ref()
            .map(|encoding| encoding.max_framerate);

        self.room
            .local_participant()
            .publish_track(LocalTrack::Video(track.clone()), publish_opts)
            .await?;

        log::info!(
            "Published camera track '{track_name}' {width}x{height} (H.264, content type: {} (is_screencast={CAMERA_SOURCE_IS_SCREENCAST}), requested encoder: {requested_encoder:?}, max bitrate: {} kbps, max fps: {}, startup floor: {} kbps, degradation: {degradation_preference:?})",
            video_content_type_label(CAMERA_SOURCE_IS_SCREENCAST),
            configured_bitrate.unwrap_or_default() / 1000,
            configured_framerate.unwrap_or_default(),
            applied_min_bitrate.unwrap_or_default() / 1000
        );
        if let Some((active_shares, bounds)) = share_live_initial {
            log_camera_share_live_engaged(
                &track_name,
                active_shares,
                base_max_bitrate,
                bounds,
                true,
            );
        }

        let background_cancel = CancellationToken::new();
        let (camera_id, startup_floor_cancel) = self.camera_share_coexistence.register_camera(
            track.clone(),
            base_max_bitrate,
            share_live_initial.is_some(),
            startup_floor_bps.map(|bps| (bps, background_cancel.clone())),
        );
        // On Windows the camera carries the same startup defect the window share
        // had, on the same MF H.264 encoder, so it takes the same fix and the
        // same release when no share is live (off Windows there is no floor and
        // no task): `release_startup_min_bitrate` polls WebRTC's selected pair
        // for loss and queueing and clears the floor on either, or after the
        // bounded hold. Nothing keeps polling a dead sender, because the task
        // observes a per-camera child token cancelled on share start or track drop.
        if let (Some(floor_bps), Some(cancel)) = (startup_floor_bps, startup_floor_cancel) {
            let track_for_floor = track.clone();
            let coexistence = self.camera_share_coexistence.clone();
            tokio::spawn(async move {
                release_startup_min_bitrate(
                    track_for_floor,
                    floor_bps,
                    cancel,
                    Some((coexistence, camera_id)),
                )
                .await;
            });
        }
        {
            let track_for_stats = track.clone();
            let cancel = background_cancel.clone();
            tokio::spawn(async move {
                log_encoder_once(
                    track_for_stats,
                    EncoderPublishOrigin::Ordinary,
                    None,
                    cancel,
                )
                .await;
            });
        }
        if log::log_enabled!(log::Level::Debug) {
            let track_for_stats = track.clone();
            let cancel = background_cancel.clone();
            tokio::spawn(async move {
                log_camera_encoder_stats(track_for_stats, cancel).await;
            });
        }
        Ok(PublishedTrack {
            room: self.room.clone(),
            rtc_source,
            track,
            published_width: Arc::new(std::sync::atomic::AtomicU32::new(width)),
            published_height: Arc::new(std::sync::atomic::AtomicU32::new(height)),
            // Inert: a camera has one source encoding and never receives a
            // share-cadence update. Mirrored so the field is never a lie.
            cadence_fps: Arc::new(std::sync::atomic::AtomicU32::new(
                frame_rate.round().max(0.0) as u32,
            )),
            published_frame_rate: frame_rate,
            resize_settle: Mutex::new(None),
            camera_size_recovery: Mutex::new(CameraSizeRecovery::default()),
            // Camera has one source encoding and never receives share-quality
            // updates; this required field is therefore inert for camera tracks.
            simulcast_ladder: FullShareSimulcastLadder::Legacy,
            quality: Arc::new(Mutex::new(ShareQuality::Full)),
            frame_seq: std::sync::atomic::AtomicU32::new(0),
            i420_pool: Mutex::new(I420BufferPool::new(width, height)),
            nv12_scratch: Mutex::new(Nv12Scratch::default()),
            native_fallback_pool: Arc::new(Mutex::new(Vec::new())),
            native_publish_disabled_by_env: false,
            native_zero_copy_latch: Mutex::new(NativeZeroCopyLatch::new()),
            source_push_spacer: Mutex::new(SourcePushSpacer::default()),
            push_drop_streak: Mutex::new(crate::logging::DropStreakDetector::default()),
            frames_pushed: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_source_boundary_log: Mutex::new(None),
            last_degenerate_skip_log: Mutex::new(None),
            last_source_degenerate_drop_log: Mutex::new(None),
            min_publish_edge: // Camera: one encoding, no ladder -- only the adapter floor applies.
            min_publishable_edge(FullShareSimulcastLadder::HighOnly),
            background_cancel,
            camera_share_coexistence: self.camera_share_coexistence.clone(),
            coexistence_role: TrackCoexistenceRole::Camera {
                id: camera_id,
                released: AtomicBool::new(false),
            },
            #[cfg(target_os = "windows")]
            geometry_reapply_warned: AtomicBool::new(false),
        })
    }

    /// Convenience for the M0 example harnesses (`publish_probe.rs`): connect
    /// and publish a single track in one call. Not used by the in-app path
    /// (`session.rs`), which needs `connect`/`publish_window` split so it can
    /// share one room across multiple windows.
    pub async fn connect_and_publish(
        url: &str,
        token: &str,
        width: u32,
        height: u32,
    ) -> Result<PublishedTrack, RoomConnectionError> {
        let room_connection = Self::connect(url, token).await?;
        room_connection.discard_compositor_events();
        room_connection.publish_window(width, height).await
    }
}

fn validate_video_toolbox_h264_size(width: u32, height: u32) -> Result<(), RoomConnectionError> {
    if width.max(height) <= VIDEO_TOOLBOX_H264_MAX_LONG_EDGE {
        return Ok(());
    }
    Err(RoomConnectionError::InvalidVideoConfig(format!(
        "share capture size {width}x{height} exceeds VideoToolbox H.264 guardrail \
         ({VIDEO_TOOLBOX_H264_MAX_LONG_EDGE}px long edge)"
    )))
}

/// WebRTC's `is_screencast` for the camera source. Must stay `false`: `true`
/// makes libwebrtc handle a webcam as screen content (maintain-resolution,
/// `kScreensharing` encoder mode), and on Windows a live window share then
/// froze the camera into a keyframe-per-PLI loop (#313).
const CAMERA_SOURCE_IS_SCREENCAST: bool = false;

/// The camera sender's RTP degradation preference. macOS pins
/// MAINTAIN_RESOLUTION: under libwebrtc's realtime default (MAINTAIN_FRAMERATE)
/// the initial frame dropper and quality scaler resize the camera, and every
/// resize re-creates the VideoToolbox encoder -- a keyframe and a frame gap
/// each time, which receivers saw as repeated freezes from 0.9.31 (#456).
/// Windows keeps the default so the camera can step down under a share (#313).
fn camera_degradation_preference() -> Option<DegradationPreference> {
    if cfg!(target_os = "macos") {
        Some(DegradationPreference::MaintainResolution)
    } else {
        None
    }
}

fn camera_video_source(width: u32, height: u32) -> NativeVideoSource {
    NativeVideoSource::new(VideoResolution { width, height }, CAMERA_SOURCE_IS_SCREENCAST)
}

/// libwebrtc's `VideoEncoderConfig::ContentType` that `is_screencast` selects.
fn video_content_type_label(is_screencast: bool) -> &'static str {
    if is_screencast {
        "screen"
    } else {
        "realtime-video"
    }
}

/// Camera encoding ceiling: the 720p30 baseline (2.5 Mbps, the pre-existing
/// fixed ceiling) scales with pixels and fps, clamped to [500 kbps, 16 Mbps].
/// 720p30 stays exactly 2.5 Mbps so defaults are unchanged; 1080p30 gets
/// ~5.6 Mbps, 4K30 clamps at 16 Mbps, and a low 480p15 request floors at
/// 500 kbps.
///
/// The frame rate is clamped first: the ceiling formula multiplies by it, and
/// the camera path is the only place a caller-supplied rate reaches an
/// encoding, so an unclamped value from a capture backend would raise the
/// published ask without bound.
fn camera_video_encoding(
    width: u32,
    height: u32,
    frame_rate: f64,
) -> livekit::options::VideoEncoding {
    const CAMERA_BASELINE_PIXELS: u64 = 1280 * 720;
    const CAMERA_BASELINE_FPS: f64 = 30.0;
    let frame_rate = frame_rate.clamp(0.0, CAMERA_CAPTURE_FPS_CAP);
    let pixels = u64::from(width) * u64::from(height);
    let scaled = CAMERA_MAX_BITRATE_BPS as f64
        * (pixels as f64 / CAMERA_BASELINE_PIXELS as f64)
        * (frame_rate / CAMERA_BASELINE_FPS);
    let max_bitrate = (scaled.round() as u64).clamp(CAMERA_MIN_BITRATE_BPS, CAMERA_MAX_CEILING_BPS);
    livekit::options::VideoEncoding {
        max_bitrate,
        max_framerate: frame_rate,
    }
}

/// Camera uses one explicit source encoding. Lower simulcast layers made fresh
/// subscriptions begin at 320x180 and climb through 640x360 even when every
/// receiver requested HIGH; a single 2.5 Mbps/30 fps encoding keeps startup at
/// source resolution on every native platform.
fn camera_publish_options(width: u32, height: u32, frame_rate: f64) -> TrackPublishOptions {
    let encoding = camera_video_encoding(width, height, frame_rate);
    TrackPublishOptions {
        source: TrackSource::Camera,
        video_codec: VideoCodec::H264,
        video_encoder: select_encoder_backend(false),
        simulcast: false,
        simulcast_layers: None,
        min_bitrate: startup_allocation_floor(|| camera_min_bitrate_bps(encoding.max_bitrate)),
        degradation_preference: camera_degradation_preference(),
        video_encoding: Some(encoding),
        frame_metadata_features: {
            let mut f = livekit::options::FrameMetadataFeatures::default();
            f.user_timestamp = true;
            f.frame_id = true;
            f
        },
        ..Default::default()
    }
}

fn window_publish_options(
    width: u32,
    height: u32,
    quality: ShareQuality,
    simulcast_ladder: FullShareSimulcastLadder,
) -> TrackPublishOptions {
    window_publish_options_for_region(width, height, quality, simulcast_ladder, false, false, None)
}

/// Resolve a publish-time startup allocation floor on the platforms that apply one.
///
/// Windows only, by product decision on #224: the floor and every number behind
/// it were measured on the Windows Media Foundation H.264 encoder, and nothing has
/// measured one on macOS (VideoToolbox), the platform most users are on. There a
/// floor would be an unmeasured startup overcommit, and on a simulcast share it
/// could also pin the wrong rung: the vendored `compute_video_encodings` puts it
/// on the encoding with the largest ceiling, which after budgeting is not always
/// the source-sized one. Every Windows publication that takes a floor carries a
/// single encoding, so there it can only land where it is meant to.
///
/// `resolve` is not called elsewhere, so no floor is resolved or logged there.
/// `None` leaves `has_min_bitrate_bps` unset, and with no floor neither publish
/// path spawns [`release_startup_min_bitrate`].
fn startup_allocation_floor(resolve: impl FnOnce() -> Option<u64>) -> Option<u64> {
    if cfg!(target_os = "windows") {
        resolve()
    } else {
        None
    }
}

/// The Windows window share's publish-time allocation floor, in bits per second.
///
/// Windows only -- see [`startup_allocation_floor`]. Every measurement below is
/// the Windows Media Foundation H.264 encoder's.
///
/// This is a FLOOR, so it raises what WebRTC's bitrate allocator is willing to
/// spend while the congestion controller's estimate is still low -- and the
/// pacer drains faster with it. That is the whole point: an encoder-side
/// target override (the removed `PETAL_MF_SCREEN_STARTUP_BITRATE` knob) left
/// the pacer draining at the estimate, so the surplus became send queue
/// (measured: 1773 ms of it) instead of bandwidth, and the share stuttered.
///
/// 12 Mbps because that is the measured value that works. The floor exists to hold the allocation above the congestion
/// controller's low equilibrium, and the controller's low point TRACKS the floor:
/// at an 8 Mbps floor it settled at 8,363-8,917 kbps and the send queue stayed at
/// 1.66 intervals with the stutter still visible; at 12 Mbps it settled at
/// 12,301+ with the queue at 0.52-0.84 and no visible stutter. Without a floor it
/// sits near 4 Mbps and the queue is 2.79 intervals, which is the stuttering
/// baseline this whole exercise started from.
///
/// Safe as a DEFAULT only because the release below is evidence-based: the
/// floor is held while the path shows no loss and no queueing, and released when
/// it does. A 12 Mbps minimum with no way out is a deliberate overcommit, which is
/// what produced 129 nacks in the 16 Mbps held test.
///
/// There is no override. `PETAL_SHARE_MIN_BITRATE` used to exist because the
/// floor alone cannot raise the allocation at all: the guard used to clamp it to
/// half the published ceiling (0.18 bits/pixel/frame at 30fps, 7.36 Mbps at
/// 1458x935, so 3.68 Mbps) -- *below* the ~4.6 Mbps the MF encoder already
/// achieves, so a floor under that guard was clamped to a value the allocator was
/// already above and changed nothing. The guard is what moved, not the floor, so
/// there is nothing left for a variable to tune.
const SHARE_MIN_BITRATE_DEFAULT_BPS: u64 = 12_000_000;

/// Resolve the window share's publish-time allocation floor for a share whose
/// published ceiling is `max_bitrate_bps`.
///
/// The floor is clamped to that ceiling, so the allocator always keeps the whole
/// published ceiling as room to back off and a share too small to carry the
/// default publishes a proportionally smaller floor rather than an impossible
/// one. `None` -- only when the ceiling leaves nothing at all -- leaves the
/// vendored RTP parameter's `has_min_bitrate_bps` unset, i.e. the wire output
/// byte-for-byte as it was before this default existed.
fn window_share_min_bitrate_bps(max_bitrate_bps: u64) -> Option<u64> {
    clamp_min_bitrate_floor(
        "window-share",
        SHARE_MIN_BITRATE_DEFAULT_BPS,
        max_bitrate_bps,
        // The share may pin its whole ceiling: the 12 Mbps default is the value
        // measured to hold the allocation above the controller's low
        // equilibrium, and a `/2` guard would clamp it to a value the encoder
        // already achieves.
        1,
    )
}

/// Override for the camera allocation floor (see [`camera_min_bitrate_bps`]).
///
/// Bits per second, `0` to disable. Windows only: there is no camera floor to
/// tune elsewhere, so it is not read there. Bounded by the same half-the-ceiling guard
/// the shipped default uses, so this can tune the camera floor DOWN but cannot
/// push it past the guard.
const PETAL_CAMERA_MIN_BITRATE_ENV: &str = "PETAL_CAMERA_MIN_BITRATE";

/// Resolve a publish-time allocation floor from an environment override.
///
/// Only the camera has one; the window share's override is retired, so its
/// floor goes through [`clamp_min_bitrate_floor`] directly.
///
/// Returns `None` when the floor is explicitly disabled, which leaves the
/// vendored RTP parameter's `has_min_bitrate_bps` unset.
fn min_bitrate_floor(
    label: &str,
    env_key: &str,
    default_bps: u64,
    max_bitrate_bps: u64,
    divisor: u64,
) -> Option<u64> {
    let requested = match std::env::var(env_key) {
        Err(std::env::VarError::NotPresent) | Err(std::env::VarError::NotUnicode(_)) => default_bps,
        Ok(raw) if raw.trim().is_empty() => default_bps,
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(bps) => bps,
            Err(_) => {
                log::warn!(
                    "publisher: ignoring invalid {env_key}={raw:?} (expected a non-negative integer number of bits per second; 0 disables the floor); using the {default_bps} bps default"
                );
                default_bps
            }
        },
    };
    if requested == 0 {
        log::info!("publisher: {label} min bitrate floor disabled by {env_key}=0");
        return None;
    }
    clamp_min_bitrate_floor(label, requested, max_bitrate_bps, divisor)
}

/// Clamp one requested allocation floor to its caller's guard, and report it.
///
/// Separate from the override lookup above so a caller with no override (the
/// window share) applies the SAME rule the camera does -- the one thing that
/// matters being that a floor must never consume the whole budget, or the
/// congestion controller has nothing left to back off to.
///
/// Returns `None` when the ceiling leaves no usable room, which leaves the
/// vendored RTP parameter's `has_min_bitrate_bps` unset and the wire output
/// byte-for-byte as it was before any of this existed.
fn clamp_min_bitrate_floor(
    label: &str,
    requested_bps: u64,
    max_bitrate_bps: u64,
    divisor: u64,
) -> Option<u64> {
    let ceiling = max_bitrate_bps / divisor.max(1);
    let applied = requested_bps.min(ceiling);
    if applied == 0 {
        return None;
    }
    if applied != requested_bps {
        log::warn!(
            "publisher: {label} min bitrate floor={requested_bps}bps exceeds the guard ceiling of {applied}bps (1/{divisor} of the {max_bitrate_bps}bps ceiling); clamping to {applied}bps so the congestion controller keeps room to back off"
        );
    } else {
        log::info!(
            "publisher: {label} min bitrate floor={applied}bps ceiling={max_bitrate_bps}bps"
        );
    }
    Some(applied)
}

/// Camera allocation floor. Windows only -- see [`startup_allocation_floor`].
///
/// Defaults to the most the ceiling guard allows rather than to a fixed bps:
/// `camera_video_encoding` derives the ceiling from resolution and frame rate
/// (~2.5 Mbps at 720p30), so one flat default would be meaningless across
/// 480p..4K. This is the same defect the share floor fixes -- the encoder clamps
/// QP at its ceiling while WebRTC's estimate is still low -- on the same MF
/// H.264 encoder, so it takes the same fix.
///
/// The guard binds sooner here than for a share: the camera ceiling is about
/// 0.09 bits/pixel/frame at 720p30, so half of it is about 0.045. If the ramp
/// only partly clears, the next lever is the camera ceiling itself, not this
/// floor.
fn camera_min_bitrate_bps(max_bitrate_bps: u64) -> Option<u64> {
    min_bitrate_floor(
        "camera",
        PETAL_CAMERA_MIN_BITRATE_ENV,
        max_bitrate_bps / MIN_BITRATE_CEILING_DIVISOR,
        max_bitrate_bps,
        MIN_BITRATE_CEILING_DIVISOR,
    )
}

#[cfg(test)]
mod window_share_min_bitrate_tests {
    use super::*;

    #[test]
    fn the_window_share_floor_is_a_constant_that_no_variable_can_move() {
        // The retired `PETAL_SHARE_MIN_BITRATE` must change nothing. Setting it
        // is safe even for a parallel test binary, because nothing in the build
        // reads it any more -- which is exactly the property under test.
        let previous = std::env::var_os("PETAL_SHARE_MIN_BITRATE");
        std::env::set_var("PETAL_SHARE_MIN_BITRATE", "1000");
        let resolved = window_share_min_bitrate_bps(16_000_000);
        match previous {
            Some(previous) => std::env::set_var("PETAL_SHARE_MIN_BITRATE", previous),
            None => std::env::remove_var("PETAL_SHARE_MIN_BITRATE"),
        }
        assert_eq!(resolved, Some(SHARE_MIN_BITRATE_DEFAULT_BPS));
    }

    #[test]
    fn the_floor_never_exceeds_the_ceiling_it_is_applied_to() {
        // The shipped guard is 1, so the floor may reach the ceiling -- the
        // measured-fixed value, not the old half that capped it at 8 Mbps.
        assert_eq!(window_share_min_bitrate_bps(16_000_000), Some(12_000_000));
        assert_eq!(window_share_min_bitrate_bps(8_000_000), Some(8_000_000));
        // Below the default the ceiling wins, and an unusable ceiling disables
        // the floor outright (wire output stays as it was).
        assert_eq!(window_share_min_bitrate_bps(240_000), Some(240_000));
        assert_eq!(window_share_min_bitrate_bps(0), None);
    }

    #[test]
    fn only_a_windows_share_publishes_with_a_startup_floor() {
        // The resolver above is platform-neutral; the publish options are where
        // the floor must stop at the platform boundary. Every ladder, so a macOS
        // simulcast share never carries one onto some rung.
        for ladder in [
            FullShareSimulcastLadder::Legacy,
            FullShareSimulcastLadder::TwoRung,
            FullShareSimulcastLadder::HighOnly,
        ] {
            let options = window_publish_options(1920, 1080, ShareQuality::Full, ladder);
            if cfg!(target_os = "windows") {
                assert!(options.min_bitrate.is_some(), "{ladder:?}");
            } else {
                assert_eq!(options.min_bitrate, None, "{ladder:?}");
            }
        }
    }
}

fn window_publish_options_for_region(
    width: u32,
    height: u32,
    quality: ShareQuality,
    simulcast_ladder: FullShareSimulcastLadder,
    is_display_region: bool,
    force_software_encoder: bool,
    pinned_cadence_fps: Option<u32>,
) -> TrackPublishOptions {
    // A Petal View track's dimensions are the selector's live ROI geometry.
    // Do not add a lower simulcast rung: its smaller frames are
    // indistinguishable from a legitimate selector shrink at the receiver.
    // Ordinary shares retain the explicit ladder for bandwidth adaptation.
    // `high-only` deliberately uses one non-simulcast full-resolution encoding
    // so the experiment isolates lower-rung funding without changing the
    // receiver's HIGH request path.
    let high_only = simulcast_ladder == FullShareSimulcastLadder::HighOnly;
    let simulcast = !is_display_region && !high_only;
    let mut simulcast_layers = (!is_display_region && !high_only)
        .then(|| share_simulcast_layers(width, height, quality, simulcast_ladder));
    let video_codec = window_video_codec();
    // #907: the top rung's published ceiling must reflect the SAME total
    // budget `layer_parameters` applies on a later live quality switch, or
    // the initial publish and a subsequent in-place update would disagree
    // about what "focused, full quality" is allowed to ask for.
    let raw_top_encoding = quality.video_encoding_at(
        width,
        height,
        published_share_cadence(quality, width, height, pinned_cadence_fps),
    );
    // #409: never publish a lower rung whose ceiling is at or above the top
    // rung's (see `keep_lower_rungs_below_top`).
    if let Some(layers) = simulcast_layers.as_mut() {
        let mut lower_bitrates: Vec<u64> =
            layers.iter().map(|layer| layer.encoding.max_bitrate).collect();
        keep_lower_rungs_below_top(&mut lower_bitrates, raw_top_encoding.max_bitrate);
        for (layer, bitrate) in layers.iter_mut().zip(lower_bitrates) {
            layer.encoding.max_bitrate = bitrate;
        }
    }
    let top_encoding = match &simulcast_layers {
        Some(layers) => {
            let lower_rungs_bitrate_bps: u64 =
                layers.iter().map(|layer| layer.encoding.max_bitrate).sum();
            livekit::options::VideoEncoding {
                max_bitrate: {
                    let budgeted = budgeted_top_bitrate(
                        raw_top_encoding.max_bitrate,
                        lower_rungs_bitrate_bps,
                    );
                    if simulcast_ladder == FullShareSimulcastLadder::ReducedQ {
                        budgeted.min(budgeted_top_bitrate(
                            raw_top_encoding.max_bitrate,
                            FULL_SIMULCAST_HALF_MIN_BITRATE_BPS,
                        ))
                    } else {
                        budgeted
                    }
                },
                max_framerate: raw_top_encoding.max_framerate,
            }
        }
        // Keep the high-only comparison's top ceiling equal to the normal
        // two-rung 1080p top ceiling; otherwise the experiment changes both
        // layer count and maximum bitrate.
        None if high_only => livekit::options::VideoEncoding {
            max_bitrate: budgeted_top_bitrate(
                raw_top_encoding.max_bitrate,
                FULL_SIMULCAST_HALF_MIN_BITRATE_BPS,
            ),
            max_framerate: raw_top_encoding.max_framerate,
        },
        // A Petal View region has no lower rungs to budget against.
        None => raw_top_encoding,
    };

    // Resolve before the struct literal consumes `top_encoding`.
    let min_bitrate =
        startup_allocation_floor(|| window_share_min_bitrate_bps(top_encoding.max_bitrate));

    TrackPublishOptions {
        source: TrackSource::Screenshare,
        video_codec,
        video_encoder: select_encoder_backend(force_software_encoder),
        // The vendored LiveKit sender applies Detailed content and
        // MaintainResolution for this Screenshare source during creation.
        // #181: macOS screencast low-latency RC/QP cap only engage on a
        // High-family H.264 profile; keep 42e01f after it as browser fallback.
        h264_profile_preference: H264ProfilePreference::HighFirst,
        // Full shares opt into simulcast with explicit layers; LiveKit's
        // screenshare defaults cap lower layers at 3-5fps and drop frames.
        simulcast,
        simulcast_layers,
        video_encoding: Some(top_encoding),
        min_bitrate,
        frame_metadata_features: frame_metadata_features(),
        ..Default::default()
    }
}

/// The exact options a focused window share publishes with, exposed so
/// `examples/startup_layer_probe` measures the selected simulcast layout
/// instead of a hand-copied mirror that can drift away from what ships.
pub fn full_share_publish_options(width: u32, height: u32) -> TrackPublishOptions {
    let configured_ladder = FullShareSimulcastLadder::from_env()
        .unwrap_or_else(|error| panic!("invalid full-share ladder configuration: {error}"));
    let ladder = effective_full_share_ladder(configured_ladder);
    window_publish_options(width, height, ShareQuality::Full, ladder)
}

/// The resolved full-share ladder rendered exactly as `publish_window_track`
/// logs it, so a measurement reports the ladder that was **computed** rather
/// than the one the operator believed they selected. Exposed for
/// `examples/startup_layer_probe`; a hand-copied mirror in the probe banner is
/// the specific failure this exists to prevent (#613/#299 joint measurement).
pub fn full_share_ladder_description(width: u32, height: u32) -> String {
    let configured_ladder = FullShareSimulcastLadder::from_env()
        .unwrap_or_else(|error| panic!("invalid full-share ladder configuration: {error}"));
    let ladder = effective_full_share_ladder(configured_ladder);
    let options = window_publish_options(width, height, ShareQuality::Full, ladder);
    full_share_ladder_log(ladder, width, height, &options)
}

/// The resolved ladder's rungs as `(rid, width, height)`, smallest first, so a
/// consumer can name a decoded frame's layer from the ladder that is actually
/// live instead of assuming a q/h/f geometry.
pub fn full_share_ladder_rungs(width: u32, height: u32) -> Vec<(String, u32, u32)> {
    let configured_ladder = FullShareSimulcastLadder::from_env()
        .unwrap_or_else(|error| panic!("invalid full-share ladder configuration: {error}"));
    let ladder = effective_full_share_ladder(configured_ladder);
    let options = window_publish_options(width, height, ShareQuality::Full, ladder);
    let mut rungs: Vec<(String, u32, u32)> = options
        .simulcast_layers
        .as_ref()
        .map(|lower| {
            ladder
                .lower_rids()
                .iter()
                .zip(lower.iter())
                .map(|(rid, layer)| ((*rid).to_string(), layer.width, layer.height))
                .collect()
        })
        .unwrap_or_default();
    rungs.push((
        if options.simulcast {
            ladder.top_rid().to_string()
        } else {
            "native".to_string()
        },
        width,
        height,
    ));
    rungs
}

/// `force_software` is the per-publication escape hatch added for #427: after a
/// wedge-recovery recreate attempt, a VideoToolbox session that is still
/// unavailable must be replaced by the software H.264 encoder instead of
/// republishing another empty track. It is NOT an environment knob and never
/// changes the default for any other publication.
fn select_encoder_backend(force_software: bool) -> VideoEncoderBackend {
    if force_software {
        log::warn!(
            "select_encoder_backend: forcing the software video encoder for this publication (#427 wedged-encoder recovery)"
        );
        return VideoEncoderBackend::Software;
    }
    #[cfg(target_os = "macos")]
    {
        // Debug-only verification knob (same contract as the Windows branch
        // below): force the libwebrtc software H.264 encoder (OpenH264)
        // instead of VideoToolbox. Live observation on macOS 26 x86_64 (VM):
        // a window track published with the VideoToolbox backend
        // (`x-livekit-video-encoder-backend=videotoolbox` in the H.264 fmtp)
        // was accepted by the SFU but NEVER announced to any other room
        // participant, while the identical publish from a Windows client
        // (`x-livekit-video-encoder-backend=hardware`, OpenH264) was
        // announced and received. Setting this env var on a debug build
        // switches the macOS track to the known-good software path so the
        // SFU-side behavior can be confirmed.
        #[cfg(debug_assertions)]
        if std::env::var("PETAL_FORCE_SOFTWARE_ENCODE").is_ok() {
            log::warn!("PETAL_FORCE_SOFTWARE_ENCODE set: forcing the software video encoder");
            return VideoEncoderBackend::Software;
        }
        VideoEncoderBackend::VideoToolbox
    }

    #[cfg(target_os = "windows")]
    {
        // Verification knob (mirrors `native_publish_disabled_by_env`): force
        // the software encoder (OpenH264) from the environment. Used to A/B
        // encoder quality — the MF hardware encoder holds a fixed QP 26 on
        // this host regardless of the bitrate budget, so the only way to
        // change its QP policy is a different backend. Available in release
        // too (an explicit env override; default is unchanged). `log_encoder_once`
        // later confirms the actual negotiated encoder implementation.
        if std::env::var("PETAL_FORCE_SOFTWARE_ENCODE").is_ok() {
            log::warn!("PETAL_FORCE_SOFTWARE_ENCODE set: forcing the software video encoder");
            return VideoEncoderBackend::Software;
        }
        VideoEncoderBackend::Hardware
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        VideoEncoderBackend::Auto
    }
}

/// #386 breadcrumb for #188 (AV1/H.264 toggle): Apple Silicon has NO
/// hardware AV1 ENCODE through at least M4 (decode-only since M3) --
/// https://jellyfin.org/docs/general/post-install/transcoding/hardware-acceleration/apple/,
/// Apple dev forums thread 722933. `VideoCodec::AV1` below will route to a
/// software (libaom) encoder on this hardware, matching #184's spike intent
/// and #188's own mandatory SW-fallback plan. #386 evaluated HEVC as the
/// real hardware efficiency tier instead but found the vendored LiveKit Rust
/// SDK's `TrackPublishOptions`/`AddTrackRequest` do not expose a backup-codec
/// mechanism (NO-GO for now -- see that issue's commit for the full finding).
fn window_video_codec() -> VideoCodec {
    let default = VideoCodec::H264;
    let Ok(value) = std::env::var(PETAL_FORCE_CODEC_ENV) else {
        return default;
    };
    let Some(codec) = forced_video_codec_from_value(&value) else {
        log::warn!(
            "ignoring unsupported {PETAL_FORCE_CODEC_ENV}={:?}; expected h264, av1, or h265",
            value
        );
        return default;
    };
    if codec != default {
        log::warn!(
            "{PETAL_FORCE_CODEC_ENV}={} set: publishing window share with {:?} for issue #184 encoder readback spike",
            value.trim(),
            codec
        );
    }
    codec
}

/// Debug-only. Compiled out of release builds so a shipped app cannot be put
/// into the slower, less-tested NV12->I420 publish path from the environment.
fn native_publish_disabled_by_env() -> bool {
    #[cfg(not(debug_assertions))]
    {
        false
    }
    #[cfg(debug_assertions)]
    {
        if std::env::var(PETAL_DISABLE_NATIVE_PUBLISH_ENV).is_err() {
            return false;
        }
        if !NATIVE_PUBLISH_ENV_WARNED.swap(true, Ordering::Relaxed) {
            log::warn!(
                "{PETAL_DISABLE_NATIVE_PUBLISH_ENV} set: native CVPixelBuffer publish path disabled; using NV12->I420 fallback from first frame"
            );
        }
        true
    }
}

/// #370: the window-share codec as the closed `window_codec` latency-summary
/// dimension (`rc_latency_telemetry::Dimension::WindowCodec`).
pub(crate) fn window_codec_label() -> &'static str {
    match window_video_codec() {
        VideoCodec::H264 => "h264",
        VideoCodec::H265 => "h265",
        VideoCodec::VP8 => "vp8",
        VideoCodec::VP9 => "vp9",
        VideoCodec::AV1 => "av1",
    }
}

fn forced_video_codec_from_value(value: &str) -> Option<VideoCodec> {
    match value.trim().to_ascii_lowercase().as_str() {
        "h264" => Some(VideoCodec::H264),
        "av1" => Some(VideoCodec::AV1),
        "h265" | "hevc" => Some(VideoCodec::H265),
        _ => None,
    }
}

fn full_share_simulcast_layers(
    width: u32,
    height: u32,
    ladder: FullShareSimulcastLadder,
) -> Vec<VideoPreset> {
    let half_width = half_dimension(width);
    let half_height = half_dimension(height);
    let quarter_width = half_dimension(half_width);
    let quarter_height = half_dimension(half_height);
    let three_quarter_width = three_quarter_dimension(width);
    let three_quarter_height = three_quarter_dimension(height);

    match ladder {
        FullShareSimulcastLadder::Legacy => vec![
            VideoPreset::new(
                quarter_width,
                quarter_height,
                full_share_quarter_layer_max_bitrate(quarter_width, quarter_height),
                FULL_SIMULCAST_QUARTER_MAX_FRAMERATE_FPS,
            ),
            VideoPreset::new(
                half_width,
                half_height,
                full_share_half_layer_max_bitrate(half_width, half_height),
                FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS,
            ),
        ],
        FullShareSimulcastLadder::LegacyBottom30 => vec![
            VideoPreset::new(
                quarter_width,
                quarter_height,
                full_share_quarter_layer_max_bitrate(quarter_width, quarter_height),
                FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS,
            ),
            VideoPreset::new(
                half_width,
                half_height,
                full_share_half_layer_max_bitrate(half_width, half_height),
                FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS,
            ),
        ],
        FullShareSimulcastLadder::Raised => vec![
            VideoPreset::new(
                half_width,
                half_height,
                full_share_half_layer_max_bitrate(half_width, half_height),
                FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS,
            ),
            VideoPreset::new(
                three_quarter_width,
                three_quarter_height,
                full_share_half_layer_max_bitrate(three_quarter_width, three_quarter_height),
                FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS,
            ),
        ],
        // The default lower rung matches LiveKit JS: scale the source by 2,
        // then let maintain-resolution shed cadence before spatial detail.
        // The SHIPPED default. Windows never reaches this arm --
        // `effective_full_share_ladder` forces `HighOnly` there -- so a
        // half-resolution rung here would land ONLY on macOS. macOS keeps the
        // three-quarter rung it ships today; changing it is a macOS ladder
        // change with its own measurement, not a side effect of Windows work.
        FullShareSimulcastLadder::TwoRung => {
            #[cfg(target_os = "windows")]
            let (lower_width, lower_height) = (half_width, half_height);
            #[cfg(not(target_os = "windows"))]
            let (lower_width, lower_height) = (three_quarter_width, three_quarter_height);
            vec![VideoPreset::new(
                lower_width,
                lower_height,
                full_share_half_layer_max_bitrate(lower_width, lower_height),
                FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS,
            )]
        }
        // Opt-in measurement ladder: kept exactly as designed, on a half rung,
        // on every platform. Unreachable unless PETAL_SHARE_LADDER says so.
        FullShareSimulcastLadder::ReducedQ => {
            vec![VideoPreset::new(
                half_width,
                half_height,
                full_share_half_layer_max_bitrate(half_width, half_height),
                FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS,
            )]
        }
        FullShareSimulcastLadder::HighOnly => Vec::new(),
    }
}

fn share_simulcast_layers(
    width: u32,
    height: u32,
    quality: ShareQuality,
    ladder: FullShareSimulcastLadder,
) -> Vec<VideoPreset> {
    let mut layers = full_share_simulcast_layers(width, height, ladder);
    if ladder == FullShareSimulcastLadder::ReducedQ {
        for layer in &mut layers {
            layer.encoding.max_bitrate =
                layer.encoding.max_bitrate.min(FULL_SIMULCAST_REDUCED_Q_MAX_BITRATE_BPS);
        }
    }
    if quality == ShareQuality::Full {
        // See `PETAL_SHARE_ENCODE_FPS_ENV`. Applied here as well as in
        // `video_encoding` because `layer_parameters` is a separate live-tuning
        // surface: leaving the top rung at the default would let a later
        // quality switch clamp the encoder back down and silently end the A/B.
        //
        // **Caps, never raises.** `Legacy` deliberately runs its adaptive bottom
        // rung at 15 fps (`LegacyBottom30` is the 30 fps variant), and an
        // assignment here flattened every rung to one cadence on a *default*
        // launch -- losing that rung even when the override was unset.
        let fps = quality.encode_fps();
        for layer in &mut layers {
            layer.encoding.max_framerate = layer.encoding.max_framerate.min(fps);
        }
    }
    if quality == ShareQuality::Reduced {
        for layer in &mut layers {
            layer.encoding.max_bitrate =
                (layer.encoding.max_bitrate / 2).max(FULL_SIMULCAST_QUARTER_MIN_BITRATE_BPS);
            layer.encoding.max_framerate = quality.capture_fps() as f64;
        }
    }
    layers
}

fn full_share_quarter_layer_max_bitrate(width: u32, height: u32) -> u64 {
    (full_share_half_layer_max_bitrate(width, height) / 2)
        .max(FULL_SIMULCAST_QUARTER_MIN_BITRATE_BPS)
        .min(FULL_SIMULCAST_QUARTER_MAX_BITRATE_BPS)
}

fn full_share_half_layer_max_bitrate(width: u32, height: u32) -> u64 {
    let pixels = u64::from(width) * u64::from(height);
    let scaled = FULL_SIMULCAST_HALF_MIN_BITRATE_BPS.saturating_mul(pixels)
        / FULL_SIMULCAST_HALF_BASE_PIXELS;

    scaled
        .max(FULL_SIMULCAST_HALF_MIN_BITRATE_BPS)
        .min(FULL_SIMULCAST_HALF_MAX_BITRATE_BPS)
}

fn half_dimension(value: u32) -> u32 {
    (value / 2).max(1)
}

fn three_quarter_dimension(value: u32) -> u32 {
    ((u64::from(value) * 3 / 4) as u32).max(1)
}

fn full_share_ladder_log(
    ladder: FullShareSimulcastLadder,
    width: u32,
    height: u32,
    options: &TrackPublishOptions,
) -> String {
    let mut rungs = options
        .simulcast_layers
        .as_ref()
        .map(|lower_layers| {
            ladder
                .lower_rids()
                .iter()
                .zip(lower_layers.iter())
                .map(|(rid, layer)| {
                    format!(
                        "rid={rid} {}x{} {:.0}fps {}bps",
                        layer.width,
                        layer.height,
                        layer.encoding.max_framerate,
                        layer.encoding.max_bitrate
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let top = options
        .video_encoding
        .as_ref()
        .expect("full-share publish options always include a top encoding");
    rungs.push(format!(
        "rid={} {}x{} {:.0}fps {}bps",
        if options.simulcast {
            ladder.top_rid()
        } else {
            "native"
        },
        width,
        height,
        top.max_framerate,
        top.max_bitrate
    ));
    format!("ladder={} {}", ladder.as_str(), rungs.join("; "))
}

fn frame_metadata_features() -> livekit::options::FrameMetadataFeatures {
    let mut features = livekit::options::FrameMetadataFeatures::default();
    features.user_timestamp = true;
    features.frame_id = true;
    features
}

/// The LiveKit track name a shared window's video track is published under
/// -- `"petal-window-{window_id}"`. Shared with the subscriber side
/// (`compositor.rs`'s `window_id_from_track_name`, the inverse of this) so
/// there is exactly one place the naming scheme is defined, not two that
/// could drift out of sync.
pub fn track_name_for_window(window_id: u32) -> String {
    format!("petal-window-{window_id}")
}

/// Parse a `window_id` back out of a track name produced by
/// `track_name_for_window`, or `None` if it doesn't match that shape (e.g. a
/// non-Petal publisher, or the M0 spike's plain `"petal-window-capture"`
/// name from an unspecified-`window_id` publish).
pub fn window_id_from_track_name(name: &str) -> Option<u32> {
    name.strip_prefix("petal-window-")?.parse().ok()
}

/// Track-name prefix a remote WEBCAM feed is published under
/// (`"petal-camera-<identity-slug>"`) -- produced by the web harness's
/// `trackNameForCamera()` (web-harness/src/main.ts), which must stay in
/// lockstep with this constant. Unlike window shares there is no numeric id
/// embedded in the name; the compositor still needs a stable u32 window key,
/// so `camera_window_id` below derives a synthetic one from the name itself.
pub const CAMERA_TRACK_PREFIX: &str = "petal-camera-";

/// Derive a synthetic, stable u32 compositor-window id for a camera track
/// name: FNV-1a over the full track name, with the top bit forced on
/// (`| 0x8000_0000`) so it can never collide with a real CGWindowID (those
/// are small kernel-assigned integers, nowhere near 2^31).
pub fn camera_window_id(track_name: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5; // FNV offset basis
    for b in track_name.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193); // FNV prime
    }
    hash | 0x8000_0000
}

/// Rust twin of the web client's `trackNameForCamera()`
/// (web-harness/src/trackNames.ts) -- MUST stay in lockstep: lowercase,
/// every run of non-[a-z0-9] collapsed to a single '-', leading/trailing '-'
/// trimmed, empty result falls back to "anon", prefixed with
/// [`CAMERA_TRACK_PREFIX`]. Same lockstep discipline as `rooms::slugify` /
/// the harness's `slugify` (commit 24c05a7): change one, change the other.
pub fn camera_track_name(identity: &str) -> String {
    let mut slug = String::with_capacity(identity.len());
    let mut last_dash = true; // suppress a leading '-'
    for c in identity.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("anon");
    }
    format!("{CAMERA_TRACK_PREFIX}{slug}")
}

const PETAL_WINDOW_TITLES_METADATA_KEY: &str = "petalWindowTitles";
const PETAL_WINDOW_SCALES_METADATA_KEY: &str = "petalWindowScales";
const PETAL_WINDOW_URLS_METADATA_KEY: &str = "petalWindowUrls";
const PETAL_WINDOW_COLOR_PROFILES_METADATA_KEY: &str = "petalWindowColorProfiles";
pub const PETAL_WINDOW_KINDS_METADATA_KEY: &str = "petalWindowKinds";
const PETAL_WINDOW_SHARE_INSTANCES_METADATA_KEY: &str = "petalWindowShareInstances";
pub const PETAL_WINDOW_CONTROL_MODES_METADATA_KEY: &str = "petalWindowControlModes";
const PETAL_WINDOW_REGIONS_METADATA_KEY: &str = "petalWindowRegions";
/// Per-share remote-control permission, host-owned. ONLY `false` entries are
/// encoded, so absence means "allowed" and a sharer that predates this key
/// keeps behaving exactly as before. This is a DISCOVERABILITY signal for the
/// receiver's affordance -- never the authorization itself, which stays on the
/// host (`remote_control.rs`) where a peer cannot influence it.
pub const PETAL_WINDOW_REMOTE_CONTROL_METADATA_KEY: &str = "petalWindowRemoteControl";
/// Marks a participant's metadata as coming from the web harness (mirrors
/// web-harness/src/trackNames.ts's PETAL_SHARER_CLIENT_METADATA_KEY -- keep
/// the two in sync by hand). This crate never writes it: absence means
/// native. `remote_control_allowed` above cannot stand in for this -- a
/// NATIVE sharer can also lock remote control off per-share
/// (`set_share_remote_control_allowed`), so that flag means "no control
/// right now", not "not native".
pub const PETAL_SHARER_CLIENT_METADATA_KEY: &str = "petalSharerClient";
pub const PETAL_IDENTITY_PALETTE_INDEX_METADATA_KEY: &str = "petalIdentityPaletteIndex";
/// #875: the sharer's currently-shared window ids, front-to-back (index 0 =
/// frontmost), as a JSON array. Older sharers omit this key entirely --
/// receivers must treat absence as "no rank data," not as "empty order."
pub const PETAL_WINDOW_Z_ORDER_METADATA_KEY: &str = "petalWindowZOrder";
/// Plugin advertisements (plugins/README.md §2.5): `{ "<pluginId>": { "v", "src", "state"? } }`.
pub const PETAL_PLUGINS_METADATA_KEY: &str = "plugins";

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SharedRegionDescriptor {
    display_id: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    /// The same selector ROI in the owning display's local coordinate space.
    /// Keep these beside the global origin so native consumers can construct
    /// ScreenCaptureKit's `sourceRect` without reconstructing display bounds.
    display_local_x: f64,
    display_local_y: f64,
    display_local_width: f64,
    display_local_height: f64,
    physical_width: u32,
    physical_height: u32,
    scale: f64,
    generation: u64,
}

#[derive(Clone, Default)]
struct ShareMetadata {
    titles: HashMap<u32, String>,
    // Local-only ownership of per-window metadata. This is never encoded for
    // receivers; it prevents an old async stop from clearing a re-share (#298).
    generations: HashMap<u32, u64>,
    scales: HashMap<u32, f64>,
    urls: HashMap<u32, String>,
    color_profiles: HashMap<u32, VideoColorProfile>,
    kinds: HashMap<u32, SharedSourceKind>,
    share_instances: HashMap<u32, String>,
    control_modes: HashMap<u32, crate::remote_control_core::RemoteControlMode>,
    regions: HashMap<u32, SharedRegionDescriptor>,
    /// Per-share remote-control permission. Absent == allowed (see the key's
    /// doc); only `false` is ever encoded.
    remote_control_allowed: HashMap<u32, bool>,
    identity_palette_index: Option<u8>,
    /// #875: front-to-back order of the currently-shared window subset (index
    /// 0 = frontmost). Not per-window like the maps above -- this is a single
    /// ordered snapshot of "what's shared, in what stacking order," refreshed
    /// externally (see `telepointer.rs`'s sender loop) whenever it changes.
    window_order: Vec<u32>,
    /// Plugin advertisements (plugins/README.md §2.5, contract
    /// `pluginStateMetadata`): `plugins[<pluginId>] = {v, src, state?}`.
    /// Owned by the main webview's plugin host via `plugin_set_state`; this
    /// struct only carries it so every metadata rewrite preserves it.
    plugins: serde_json::Map<String, serde_json::Value>,
}

fn region_descriptor(window_id: u32) -> Option<SharedRegionDescriptor> {
    let source = crate::region_window::resolve(window_id)?;
    let display = source.display?;
    let physical = display.clipped_physical_roi(source.frame)?;
    Some(SharedRegionDescriptor {
        display_id: display.id,
        x: source.frame.x,
        y: source.frame.y,
        width: source.frame.width,
        height: source.frame.height,
        display_local_x: source.frame.x - display.frame.x,
        display_local_y: source.frame.y - display.frame.y,
        display_local_width: source.frame.width,
        display_local_height: source.frame.height,
        // Metadata describes the selector canvas, not only the currently
        // visible overlap. The receiver uses this geometry for FullControl.
        physical_width: physical.output_width,
        physical_height: physical.output_height,
        scale: display.scale,
        generation: source.generation.0,
    })
}

fn clear_share_metadata_for_generation(
    metadata: &mut ShareMetadata,
    window_id: u32,
    started_seq: u64,
) -> bool {
    if metadata.generations.get(&window_id) != Some(&started_seq) {
        return false;
    }
    metadata.titles.remove(&window_id);
    metadata.generations.remove(&window_id);
    metadata.scales.remove(&window_id);
    metadata.urls.remove(&window_id);
    metadata.color_profiles.remove(&window_id);
    metadata.kinds.remove(&window_id);
    metadata.share_instances.remove(&window_id);
    metadata.control_modes.remove(&window_id);
    metadata.regions.remove(&window_id);
    metadata.remote_control_allowed.remove(&window_id);
    true
}

/// Pure generation-checked `urls` mutation (#915), extracted so it can be
/// unit tested directly the same way `clear_share_metadata_for_generation`
/// is -- `RoomConnection::set_shared_window_url_for_generation` wraps this
/// with the signaling `set_metadata` publish, which needs a live LiveKit
/// room and isn't constructible in a unit test. Returns whether the
/// generation matched (and the mutation was applied).
fn stage_shared_window_url(
    metadata: &mut ShareMetadata,
    window_id: u32,
    started_seq: u64,
    url: Option<String>,
) -> bool {
    if metadata.generations.get(&window_id) != Some(&started_seq) {
        return false;
    }
    match url.and_then(|u| crate::browser_url::privacy_minimized_openable_url(&u)) {
        Some(url) => {
            metadata.urls.insert(window_id, url);
        }
        None => {
            metadata.urls.remove(&window_id);
        }
    }
    true
}

fn encode_window_metadata(metadata: &ShareMetadata) -> String {
    let mut root = serde_json::Map::new();
    let mut encoded_titles = serde_json::Map::new();
    for (window_id, title) in &metadata.titles {
        encoded_titles.insert(
            window_id.to_string(),
            serde_json::Value::String(title.clone()),
        );
    }
    let mut encoded_scales = serde_json::Map::new();
    for (window_id, scale) in &metadata.scales {
        if scale.is_finite() && *scale > 0.0 {
            let Some(n) = serde_json::Number::from_f64(*scale) else {
                continue;
            };
            encoded_scales.insert(window_id.to_string(), serde_json::Value::Number(n));
        }
    }
    root.insert(
        PETAL_WINDOW_TITLES_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_titles),
    );
    root.insert(
        PETAL_WINDOW_SCALES_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_scales),
    );
    let mut encoded_urls = serde_json::Map::new();
    for (window_id, url) in &metadata.urls {
        if let Some(url) = crate::browser_url::privacy_minimized_openable_url(url) {
            encoded_urls.insert(window_id.to_string(), serde_json::Value::String(url));
        }
    }
    root.insert(
        PETAL_WINDOW_URLS_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_urls),
    );
    let mut encoded_color_profiles = serde_json::Map::new();
    for (window_id, color_profile) in &metadata.color_profiles {
        match serde_json::to_value(color_profile) {
            Ok(value) if value.is_object() => {
                encoded_color_profiles.insert(window_id.to_string(), value);
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!(
                    "publisher: failed to encode color profile metadata for window {window_id}: {e}"
                );
            }
        }
    }
    root.insert(
        PETAL_WINDOW_COLOR_PROFILES_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_color_profiles),
    );
    let mut encoded_kinds = serde_json::Map::new();
    for (window_id, kind) in &metadata.kinds {
        encoded_kinds.insert(
            window_id.to_string(),
            serde_json::Value::String(kind.as_wire().to_string()),
        );
    }
    root.insert(
        PETAL_WINDOW_KINDS_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_kinds),
    );
    let mut encoded_share_instances = serde_json::Map::new();
    for (window_id, share_instance_id) in &metadata.share_instances {
        if !share_instance_id.is_empty() {
            encoded_share_instances.insert(
                window_id.to_string(),
                serde_json::Value::String(share_instance_id.clone()),
            );
        }
    }
    root.insert(
        PETAL_WINDOW_SHARE_INSTANCES_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_share_instances),
    );
    let mut encoded_regions = serde_json::Map::new();
    for (window_id, region) in &metadata.regions {
        if let Ok(value) = serde_json::to_value(region) {
            encoded_regions.insert(window_id.to_string(), value);
        }
    }
    root.insert(
        PETAL_WINDOW_REGIONS_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_regions),
    );
    let mut encoded_control_modes = serde_json::Map::new();
    for (window_id, mode) in &metadata.control_modes {
        if let Ok(value) = serde_json::to_value(mode) {
            encoded_control_modes.insert(window_id.to_string(), value);
        }
    }
    root.insert(
        PETAL_WINDOW_CONTROL_MODES_METADATA_KEY.to_string(),
        serde_json::Value::Object(encoded_control_modes),
    );
    // Only DENIALS are encoded. Absence therefore means "allowed", which is
    // what keeps a pre-key sharer behaving as before, and keeps the common
    // case (everything allowed) off the wire entirely.
    let mut encoded_remote_control = serde_json::Map::new();
    for (window_id, allowed) in &metadata.remote_control_allowed {
        if !*allowed {
            encoded_remote_control.insert(window_id.to_string(), serde_json::Value::Bool(false));
        }
    }
    if !encoded_remote_control.is_empty() {
        root.insert(
            PETAL_WINDOW_REMOTE_CONTROL_METADATA_KEY.to_string(),
            serde_json::Value::Object(encoded_remote_control),
        );
    }
    if let Some(index) = metadata.identity_palette_index.filter(|index| *index < 6) {
        root.insert(
            PETAL_IDENTITY_PALETTE_INDEX_METADATA_KEY.to_string(),
            serde_json::Value::Number(serde_json::Number::from(index)),
        );
    }
    let encoded_window_order: Vec<serde_json::Value> = metadata
        .window_order
        .iter()
        .map(|window_id| serde_json::Value::Number(serde_json::Number::from(*window_id)))
        .collect();
    root.insert(
        PETAL_WINDOW_Z_ORDER_METADATA_KEY.to_string(),
        serde_json::Value::Array(encoded_window_order),
    );
    if !metadata.plugins.is_empty() {
        root.insert(
            PETAL_PLUGINS_METADATA_KEY.to_string(),
            serde_json::Value::Object(metadata.plugins.clone()),
        );
    }
    serde_json::Value::Object(root).to_string()
}

/// If `order` differs from the currently staged z-order, stage it and return
/// the new value for the caller to encode + publish; `None` means "unchanged,
/// skip the republish entirely." Kept as a pure, synchronous helper (rather
/// than folded into the async `set_shared_window_order` below) so the
/// republish-only-on-change behavior is directly unit-testable without a live
/// `Room`/`LocalParticipant`.
fn stage_shared_window_order(metadata: &mut ShareMetadata, order: Vec<u32>) -> Option<Vec<u32>> {
    if metadata.window_order == order {
        None
    } else {
        metadata.window_order = order.clone();
        Some(order)
    }
}

/// Decode the `petalWindowZOrder` participant-metadata key (#875): the
/// sharer's currently-shared window ids, front-to-back (index 0 = frontmost).
/// `None` means either the key is absent (an older sharer, or this sharer has
/// not yet published an order) or the value is malformed -- callers must not
/// distinguish those two cases, since both mean "no rank data available."
pub fn shared_window_z_order_from_metadata(metadata: &str) -> Option<Vec<u32>> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    let array = value.get(PETAL_WINDOW_Z_ORDER_METADATA_KEY)?.as_array()?;
    let mut order = Vec::with_capacity(array.len());
    for entry in array {
        let id = entry.as_u64()?;
        order.push(u32::try_from(id).ok()?);
    }
    Some(order)
}

/// This window's front-to-back rank within `shared_window_z_order_from_metadata`'s
/// order (0 = frontmost), or `None` if the key is absent/malformed or this
/// window id is not present in the order.
pub fn shared_window_z_rank_from_metadata(metadata: &str, window_id: u32) -> Option<u32> {
    let order = shared_window_z_order_from_metadata(metadata)?;
    order
        .iter()
        .position(|&id| id == window_id)
        .map(|index| index as u32)
}

pub fn identity_palette_index_from_metadata(metadata: &str) -> Option<u8> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    let raw = value
        .get(PETAL_IDENTITY_PALETTE_INDEX_METADATA_KEY)?
        .as_u64()?;
    (raw < 6).then_some(raw as u8)
}

/// Whether `metadata` contains Petal's authoritative shared-window title
/// map. An empty map is meaningful: it is the metadata state after the last
/// share stopped. Callers use this distinction to avoid treating unrelated or
/// legacy participant metadata as a teardown signal.
pub fn has_shared_window_title_metadata(metadata: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata) else {
        return false;
    };
    value
        .get(PETAL_WINDOW_TITLES_METADATA_KEY)
        .is_some_and(serde_json::Value::is_object)
}

pub fn shared_window_title_from_metadata(metadata: &str, window_id: u32) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    value
        .get(PETAL_WINDOW_TITLES_METADATA_KEY)?
        .get(window_id.to_string())?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn shared_window_scale_from_metadata(metadata: &str, window_id: u32) -> Option<f64> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    value
        .get(PETAL_WINDOW_SCALES_METADATA_KEY)?
        .get(window_id.to_string())?
        .as_f64()
        .filter(|scale| scale.is_finite() && *scale > 0.0)
}

pub fn shared_window_url_from_metadata(metadata: &str, window_id: u32) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    value
        .get(PETAL_WINDOW_URLS_METADATA_KEY)?
        .get(window_id.to_string())?
        .as_str()
        .and_then(crate::browser_url::privacy_minimized_openable_url)
}

pub fn shared_window_kind_from_metadata(metadata: &str, window_id: u32) -> SharedSourceKind {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata) else {
        return SharedSourceKind::Window;
    };
    value
        .get(PETAL_WINDOW_KINDS_METADATA_KEY)
        .and_then(|kinds| kinds.get(window_id.to_string()))
        .and_then(|value| value.as_str())
        .and_then(SharedSourceKind::from_wire)
        .unwrap_or(SharedSourceKind::Window)
}

/// Initial selector canvas dimensions for Petal View. The publication
/// dimension can be unavailable briefly when the first subscription lands,
/// while the metadata already carries the native ROI geometry. Receivers use
/// this to avoid resizing to the first low simulcast frame.
pub fn shared_window_region_physical_size_from_metadata(
    metadata: &str,
    window_id: u32,
) -> Option<(u32, u32)> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    let region = value
        .get(PETAL_WINDOW_REGIONS_METADATA_KEY)?
        .get(window_id.to_string())?;
    let width = region.get("physicalWidth")?.as_u64()?.try_into().ok()?;
    let height = region.get("physicalHeight")?.as_u64()?.try_into().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

pub fn shared_window_share_instance_from_metadata(
    metadata: &str,
    window_id: u32,
) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    value
        .get(PETAL_WINDOW_SHARE_INSTANCES_METADATA_KEY)?
        .get(window_id.to_string())?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Receiver side of the sharer-chosen control mode (`petalWindowControlModes`
/// Whether the sharer permits remote control of one window.
///
/// Defaults to `true` on absent, unparseable, or unexpected values: only an
/// explicit `false` denies. That fail-OPEN default is safe precisely because
/// this is not the security gate -- it drives the receiver's affordance, while
/// `remote_control.rs` independently re-checks the host's own state before any
/// input reaches the OS. Failing closed here would instead hide the button for
/// every sharer that predates the key.
pub fn shared_window_remote_control_allowed_from_metadata(metadata: &str, window_id: u32) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata) else {
        return true;
    };
    value
        .get(PETAL_WINDOW_REMOTE_CONTROL_METADATA_KEY)
        .and_then(|entries| entries.get(window_id.to_string()))
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// Which kind of Petal client published a share, from
/// `PETAL_SHARER_CLIENT_METADATA_KEY`. A plain, closed value owned by this
/// module -- not the Sentry-facing tag type (`logging::SharerKindTag`),
/// which converts from this rather than this module depending on logging's
/// Sentry machinery (the same split `BrowserUrlExtractionCauseTag`'s doc
/// comment documents elsewhere in this codebase).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharerClientKind {
    Native,
    Web,
}

/// Absence of the key means native (this crate never writes it, and every
/// sharer predating this key IS native); a present but unrecognized value
/// also degrades to Native, matching that same pre-key default.
pub fn shared_window_sharer_client_from_metadata(metadata: &str) -> SharerClientKind {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata) else {
        return SharerClientKind::Native;
    };
    match value
        .get(PETAL_SHARER_CLIENT_METADATA_KEY)
        .and_then(|value| value.as_str())
    {
        Some("web") => SharerClientKind::Web,
        _ => SharerClientKind::Native,
    }
}

/// metadata). Unknown/absent defaults to FullControl for displays and
/// cursor-preserving for windows.
pub fn shared_window_control_mode_from_metadata(
    metadata: &str,
    window_id: u32,
) -> crate::remote_control_core::RemoteControlMode {
    let display = matches!(
        shared_window_kind_from_metadata(metadata, window_id),
        SharedSourceKind::Display | SharedSourceKind::DisplayRegion
    );
    let default = if display {
        crate::remote_control_core::RemoteControlMode::FullControl
    } else {
        crate::remote_control_core::RemoteControlMode::CursorPreserving
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata) else {
        return default;
    };
    let Some(mode) = value
        .get(PETAL_WINDOW_CONTROL_MODES_METADATA_KEY)
        .and_then(|modes| modes.get(window_id.to_string()))
        .and_then(|value| value.as_str())
    else {
        return default;
    };
    match mode.trim() {
        "fullControl" | "full-control" => {
            crate::remote_control_core::RemoteControlMode::FullControl
        }
        "cursorPreserving" | "cursor-preserving" => {
            crate::remote_control_core::RemoteControlMode::CursorPreserving
        }
        _ => default,
    }
}

pub(crate) fn shared_window_color_profile_from_metadata(
    metadata: &str,
    window_id: u32,
) -> Option<VideoColorProfile> {
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    serde_json::from_value(
        value
            .get(PETAL_WINDOW_COLOR_PROFILES_METADATA_KEY)?
            .get(window_id.to_string())?
            .clone(),
    )
    .ok()
}

pub(crate) fn published_window_color_profile(
    capture_color_profile: VideoColorProfile,
) -> VideoColorProfile {
    capture_color_profile
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppleBgraToI420Conversion {
    Bt601VideoRange,
    Bt601FullRange,
    Bt709VideoRange,
    Bt709FullRange,
}

fn apple_bgra_to_i420_conversion(profile: VideoColorProfile) -> AppleBgraToI420Conversion {
    use crate::video_color::{MatrixCoefficients, PixelRange};

    match (profile.matrix, profile.range) {
        (MatrixCoefficients::Bt601, PixelRange::Video) => {
            AppleBgraToI420Conversion::Bt601VideoRange
        }
        (MatrixCoefficients::Bt601, PixelRange::Full) => AppleBgraToI420Conversion::Bt601FullRange,
        (MatrixCoefficients::Bt709, PixelRange::Video) => {
            AppleBgraToI420Conversion::Bt709VideoRange
        }
        (MatrixCoefficients::Bt709, PixelRange::Full) => AppleBgraToI420Conversion::Bt709FullRange,
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_apple_bgra_to_i420(
    src_bgra: &[u8],
    src_stride: usize,
    dst_y: &mut [u8],
    dst_stride_y: u32,
    dst_u: &mut [u8],
    dst_stride_u: u32,
    dst_v: &mut [u8],
    dst_stride_v: u32,
    width: u32,
    height: u32,
    profile: VideoColorProfile,
) -> bool {
    if validated_bgra_layout(
        src_bgra,
        src_stride,
        dst_y,
        dst_stride_y,
        dst_u,
        dst_stride_u,
        dst_v,
        dst_stride_v,
        width,
        height,
    )
    .is_none()
    {
        return false;
    }

    #[cfg(target_os = "macos")]
    {
        match apple_bgra_to_i420_conversion(profile) {
            AppleBgraToI420Conversion::Bt601VideoRange => unsafe {
                yuv_sys::rs_ARGBToI420(
                    src_bgra.as_ptr(),
                    src_stride as i32,
                    dst_y.as_mut_ptr(),
                    dst_stride_y as i32,
                    dst_u.as_mut_ptr(),
                    dst_stride_u as i32,
                    dst_v.as_mut_ptr(),
                    dst_stride_v as i32,
                    width as i32,
                    height as i32,
                ) == 0
            },
            AppleBgraToI420Conversion::Bt601FullRange => unsafe {
                yuv_sys::rs_ARGBToJ420(
                    src_bgra.as_ptr(),
                    src_stride as i32,
                    dst_y.as_mut_ptr(),
                    dst_stride_y as i32,
                    dst_u.as_mut_ptr(),
                    dst_stride_u as i32,
                    dst_v.as_mut_ptr(),
                    dst_stride_v as i32,
                    width as i32,
                    height as i32,
                ) == 0
            },
            AppleBgraToI420Conversion::Bt709VideoRange
            | AppleBgraToI420Conversion::Bt709FullRange => convert_apple_bgra_to_i420_rust(
                src_bgra,
                src_stride,
                dst_y,
                dst_stride_y,
                dst_u,
                dst_stride_u,
                dst_v,
                dst_stride_v,
                width,
                height,
                profile,
            ),
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        convert_apple_bgra_to_i420_rust(
            src_bgra,
            src_stride,
            dst_y,
            dst_stride_y,
            dst_u,
            dst_stride_u,
            dst_v,
            dst_stride_v,
            width,
            height,
            profile,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn validated_bgra_layout(
    src_bgra: &[u8],
    src_stride: usize,
    dst_y: &[u8],
    dst_stride_y: u32,
    dst_u: &[u8],
    dst_stride_u: u32,
    dst_v: &[u8],
    dst_stride_v: u32,
    width: u32,
    height: u32,
) -> Option<()> {
    if width == 0
        || height == 0
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || src_stride > i32::MAX as usize
        || dst_stride_y > i32::MAX as u32
        || dst_stride_u > i32::MAX as u32
        || dst_stride_v > i32::MAX as u32
        // libyuv's ARGB row-pair loop doubles these two strides in signed
        // int arithmetic before advancing to the second row.
        || (height >= 2
            && (src_stride > (i32::MAX / 2) as usize
                || dst_stride_y > (i32::MAX / 2) as u32))
    {
        return None;
    }

    let width = width as usize;
    let height = height as usize;
    let src_row_bytes = width.checked_mul(4)?;
    let chroma_width = width.checked_add(1)?.checked_div(2)?;
    let chroma_height = height.checked_add(1)?.checked_div(2)?;
    let dst_stride_y = dst_stride_y as usize;
    let dst_stride_u = dst_stride_u as usize;
    let dst_stride_v = dst_stride_v as usize;

    if src_stride < src_row_bytes
        || dst_stride_y < width
        || dst_stride_u < chroma_width
        || dst_stride_v < chroma_width
        // Captured BGRA contains the complete bytes-per-row * height extent.
        // Reject both shorter and larger buffers so stale geometry cannot be
        // paired with a payload from another resolution before libyuv (#500).
        || src_bgra.len() != strided_plane_full_len(src_stride, height)?
        // libyuv advances destination pointers by whole strides after its
        // final row pair, so every destination needs full-stride backing.
        || dst_y.len() < strided_plane_full_len(dst_stride_y, height)?
        || dst_u.len() < strided_plane_full_len(dst_stride_u, chroma_height)?
        || dst_v.len() < strided_plane_full_len(dst_stride_v, chroma_height)?
    {
        return None;
    }

    Some(())
}

#[allow(clippy::too_many_arguments)]
fn convert_apple_bgra_to_i420_rust(
    src_bgra: &[u8],
    src_stride: usize,
    dst_y: &mut [u8],
    dst_stride_y: u32,
    dst_u: &mut [u8],
    dst_stride_u: u32,
    dst_v: &mut [u8],
    dst_stride_v: u32,
    width: u32,
    height: u32,
    profile: VideoColorProfile,
) -> bool {
    let width = width as usize;
    let height = height as usize;
    let dst_stride_y = dst_stride_y as usize;
    let dst_stride_u = dst_stride_u as usize;
    let dst_stride_v = dst_stride_v as usize;
    if width == 0 || height == 0 {
        return true;
    }
    if src_stride < width.saturating_mul(4)
        || src_bgra.len() < src_stride.saturating_mul(height)
        || dst_y.len() < dst_stride_y.saturating_mul(height)
    {
        log::warn!("publisher: BGRA->I420 input/output buffer is too small for {width}x{height}");
        return false;
    }

    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    if dst_u.len() < dst_stride_u.saturating_mul(chroma_height)
        || dst_v.len() < dst_stride_v.saturating_mul(chroma_height)
        || dst_stride_y < width
        || dst_stride_u < chroma_width
        || dst_stride_v < chroma_width
    {
        log::warn!("publisher: I420 destination strides are too small for {width}x{height}");
        return false;
    }

    for chroma_y in 0..chroma_height {
        let src_y0 = chroma_y * 2;
        for chroma_x in 0..chroma_width {
            let src_x0 = chroma_x * 2;
            let mut cb_sum = 0u16;
            let mut cr_sum = 0u16;
            let mut samples = 0u16;

            for dy in 0..2 {
                let y = src_y0 + dy;
                if y >= height {
                    continue;
                }
                let src_row = y * src_stride;
                let dst_y_row = y * dst_stride_y;
                for dx in 0..2 {
                    let x = src_x0 + dx;
                    if x >= width {
                        continue;
                    }
                    let src_offset = src_row + (x * 4);
                    let pixel = [
                        src_bgra[src_offset],
                        src_bgra[src_offset + 1],
                        src_bgra[src_offset + 2],
                        src_bgra[src_offset + 3],
                    ];
                    let ycbcr = video_color::rgb_to_ycbcr_8bit(
                        video_color::apple_bgra_to_rgb8(pixel),
                        profile,
                    );
                    dst_y[dst_y_row + x] = ycbcr.y;
                    cb_sum += u16::from(ycbcr.cb);
                    cr_sum += u16::from(ycbcr.cr);
                    samples += 1;
                }
            }

            let rounding = samples / 2;
            dst_u[(chroma_y * dst_stride_u) + chroma_x] = ((cb_sum + rounding) / samples) as u8;
            dst_v[(chroma_y * dst_stride_v) + chroma_x] = ((cr_sum + rounding) / samples) as u8;
        }
    }

    true
}

#[allow(clippy::too_many_arguments)]
fn convert_nv12_to_i420(
    y: &[u8],
    y_stride: u32,
    uv: &[u8],
    uv_stride: u32,
    dst_y: &mut [u8],
    dst_stride_y: u32,
    dst_u: &mut [u8],
    dst_stride_u: u32,
    dst_v: &mut [u8],
    dst_stride_v: u32,
    width: u32,
    height: u32,
) -> bool {
    convert_nv12_to_i420_with_scratch(
        &mut Nv12Scratch::default(),
        y,
        y_stride,
        uv,
        uv_stride,
        dst_y,
        dst_stride_y,
        dst_u,
        dst_stride_u,
        dst_v,
        dst_stride_v,
        width,
        height,
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_nv12_to_i420_with_scratch(
    scratch: &mut Nv12Scratch,
    y: &[u8],
    y_stride: u32,
    uv: &[u8],
    uv_stride: u32,
    dst_y: &mut [u8],
    dst_stride_y: u32,
    dst_u: &mut [u8],
    dst_stride_u: u32,
    dst_v: &mut [u8],
    dst_stride_v: u32,
    width: u32,
    height: u32,
) -> bool {
    let Some(layout) = validated_nv12_layout(
        y,
        y_stride,
        uv,
        uv_stride,
        dst_y,
        dst_stride_y,
        dst_u,
        dst_stride_u,
        dst_v,
        dst_stride_v,
        width,
        height,
    ) else {
        return false;
    };

    // CoreVideo owns padding implied by bytes-per-row, but the copied plane
    // ends exactly at its last reported byte. libyuv's vectorized row kernels
    // may read a full vector at the visible tail. Normalize into initialized,
    // over-padded rows before crossing the unsafe FFI boundary (#328).
    let Some(y_padded_stride) = fill_padded_nv12_plane(
        &mut scratch.y,
        y,
        y_stride as usize,
        layout.width,
        layout.height,
    ) else {
        return false;
    };
    let Some(uv_padded_stride) = fill_padded_nv12_plane(
        &mut scratch.uv,
        uv,
        uv_stride as usize,
        layout.uv_row_bytes,
        layout.chroma_height,
    ) else {
        return false;
    };

    #[cfg(target_os = "macos")]
    {
        unsafe {
            yuv_sys::rs_NV12ToI420(
                scratch.y.as_ptr(),
                y_padded_stride as i32,
                scratch.uv.as_ptr(),
                uv_padded_stride as i32,
                dst_y.as_mut_ptr(),
                dst_stride_y as i32,
                dst_u.as_mut_ptr(),
                dst_stride_u as i32,
                dst_v.as_mut_ptr(),
                dst_stride_v as i32,
                width as i32,
                height as i32,
            ) == 0
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        copy_nv12_to_i420_rust(
            &scratch.y,
            y_padded_stride,
            &scratch.uv,
            uv_padded_stride,
            dst_y,
            dst_stride_y as usize,
            dst_u,
            dst_stride_u as usize,
            dst_v,
            dst_stride_v as usize,
            layout,
        )
    }
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::too_many_arguments)]
fn copy_nv12_to_i420_rust(
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    dst_y: &mut [u8],
    dst_stride_y: usize,
    dst_u: &mut [u8],
    dst_stride_u: usize,
    dst_v: &mut [u8],
    dst_stride_v: usize,
    layout: ValidatedNv12Layout,
) -> bool {
    for row in 0..layout.height {
        let source = &y[row * y_stride..row * y_stride + layout.width];
        let destination = &mut dst_y[row * dst_stride_y..row * dst_stride_y + layout.width];
        destination.copy_from_slice(source);
    }

    let chroma_width = layout.width.div_ceil(2);
    for row in 0..layout.chroma_height {
        let source = &uv[row * uv_stride..row * uv_stride + layout.uv_row_bytes];
        let u_row = &mut dst_u[row * dst_stride_u..row * dst_stride_u + chroma_width];
        let v_row = &mut dst_v[row * dst_stride_v..row * dst_stride_v + chroma_width];
        for column in 0..chroma_width {
            u_row[column] = source[column * 2];
            v_row[column] = source[column * 2 + 1];
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidatedNv12Layout {
    width: usize,
    height: usize,
    chroma_height: usize,
    uv_row_bytes: usize,
}

#[derive(Debug, Default)]
struct Nv12Scratch {
    y: Vec<u8>,
    uv: Vec<u8>,
}

#[allow(clippy::too_many_arguments)]
fn validated_nv12_layout(
    y: &[u8],
    y_stride: u32,
    uv: &[u8],
    uv_stride: u32,
    dst_y: &[u8],
    dst_stride_y: u32,
    dst_u: &[u8],
    dst_stride_u: u32,
    dst_v: &[u8],
    dst_stride_v: u32,
    width: u32,
    height: u32,
) -> Option<ValidatedNv12Layout> {
    if width == 0
        || height == 0
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || y_stride > i32::MAX as u32
        || uv_stride > i32::MAX as u32
        || dst_stride_y > i32::MAX as u32
        || dst_stride_u > i32::MAX as u32
        || dst_stride_v > i32::MAX as u32
    {
        return None;
    }

    let width = width as usize;
    let height = height as usize;
    let chroma_width = width.checked_add(1)?.checked_div(2)?;
    let chroma_height = height.checked_add(1)?.checked_div(2)?;
    let uv_row_bytes = chroma_width.checked_mul(2)?;
    let y_stride = y_stride as usize;
    let uv_stride = uv_stride as usize;
    let dst_stride_y = dst_stride_y as usize;
    let dst_stride_u = dst_stride_u as usize;
    let dst_stride_v = dst_stride_v as usize;

    if y_stride < width
        || uv_stride < uv_row_bytes
        || dst_stride_y < width
        || dst_stride_u < chroma_width
        || dst_stride_v < chroma_width
        // The source slices come from one locked CVPixelBuffer plane and are
        // copied with its complete bytes-per-row * plane-height extent. Do
        // not accept a larger plane here: that can mean dimensions/strides
        // from a previous resolution were paired with the current buffer,
        // causing each following row to be read at the wrong vertical offset
        // (#495). A mismatched frame must be dropped before libyuv sees it.
        || y.len() != strided_plane_full_len(y_stride, height)?
        || uv.len() != strided_plane_full_len(uv_stride, chroma_height)?
        || dst_y.len() < strided_plane_len(dst_stride_y, height, width)?
        || dst_u.len() < strided_plane_len(dst_stride_u, chroma_height, chroma_width)?
        || dst_v.len() < strided_plane_len(dst_stride_v, chroma_height, chroma_width)?
    {
        return None;
    }

    Some(ValidatedNv12Layout {
        width,
        height,
        chroma_height,
        uv_row_bytes,
    })
}

fn strided_plane_len(stride: usize, rows: usize, visible_row_bytes: usize) -> Option<usize> {
    rows.checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(visible_row_bytes)
}

fn strided_plane_full_len(stride: usize, rows: usize) -> Option<usize> {
    stride.checked_mul(rows)
}

fn fill_padded_nv12_plane(
    bytes: &mut Vec<u8>,
    src: &[u8],
    src_stride: usize,
    visible_row_bytes: usize,
    rows: usize,
) -> Option<usize> {
    const SIMD_ALIGNMENT: usize = 64;
    const SIMD_TAIL_PADDING: usize = 64;

    let aligned = visible_row_bytes
        .checked_add(SIMD_ALIGNMENT - 1)?
        .checked_div(SIMD_ALIGNMENT)?
        .checked_mul(SIMD_ALIGNMENT)?;
    let stride = aligned.checked_add(SIMD_TAIL_PADDING)?;
    if stride > i32::MAX as usize {
        return None;
    }
    let len = stride.checked_mul(rows)?;
    if bytes.capacity() < len {
        bytes.try_reserve_exact(len - bytes.capacity()).ok()?;
    }
    bytes.resize(len, 0);
    bytes.fill(0);
    for row in 0..rows {
        let src_start = row.checked_mul(src_stride)?;
        let src_end = src_start.checked_add(visible_row_bytes)?;
        let dst_start = row.checked_mul(stride)?;
        let dst_end = dst_start.checked_add(visible_row_bytes)?;
        bytes
            .get_mut(dst_start..dst_end)?
            .copy_from_slice(src.get(src_start..src_end)?);
    }
    Some(stride)
}

#[cfg(test)]
mod track_name_tests {
    use super::*;

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ContractFixture {
        window_tracks: Vec<WindowTrackVector>,
        camera_tracks: Vec<CameraTrackVector>,
        source_kind_metadata: SourceKindMetadataVector,
        source_scale_metadata: SourceScaleMetadataVector,
        identity_palette_metadata: IdentityPaletteMetadataVector,
        window_z_order_metadata: WindowZOrderMetadataVector,
        window_url_metadata: WindowUrlMetadataVector,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct WindowTrackVector {
        window_id: u32,
        track_name: String,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CameraTrackVector {
        identity: String,
        track_name: String,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct SourceKindMetadataVector {
        metadata: String,
        display_window_id: u32,
        window_window_id: u32,
        missing_window_id: u32,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct SourceScaleMetadataVector {
        metadata: String,
        downscaled_window_id: u32,
        retina_window_id: u32,
        invalid_window_id: u32,
        missing_window_id: u32,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct IdentityPaletteMetadataVector {
        metadata: String,
        palette_index: u8,
        window_id: u32,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct WindowZOrderMetadataVector {
        metadata: String,
        ordered_window_ids: Vec<u32>,
        frontmost_window_id: u32,
        middle_window_id: u32,
        backmost_window_id: u32,
        missing_window_id: u32,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct WindowUrlMetadataVector {
        metadata: String,
        plain_window_id: u32,
        plain_url: String,
        minimized_window_id: u32,
        minimized_url: String,
        non_http_window_id: u32,
        missing_window_id: u32,
    }

    fn contract_fixture() -> ContractFixture {
        serde_json::from_str(include_str!(
            "../../../../../contracts/petal-contracts.json"
        ))
        .unwrap()
    }

    #[test]
    fn round_trips_window_id_through_track_name() {
        let name = track_name_for_window(4242);
        assert_eq!(name, "petal-window-4242");
        assert_eq!(window_id_from_track_name(&name), Some(4242));
    }

    #[test]
    fn non_matching_track_names_parse_to_none() {
        assert_eq!(window_id_from_track_name("petal-window-capture"), None);
        assert_eq!(window_id_from_track_name("camera"), None);
        assert_eq!(window_id_from_track_name(""), None);
    }

    #[test]
    fn camera_window_id_is_stable_and_high_bit_tagged() {
        let a = camera_window_id("petal-camera-web-tester");
        let b = camera_window_id("petal-camera-web-tester");
        assert_eq!(a, b, "same name must hash to the same id");
        assert!(
            a & 0x8000_0000 != 0,
            "high bit must be set to avoid CGWindowID collisions"
        );
        let c = camera_window_id("petal-camera-other");
        assert_ne!(a, c, "different names should (practically) not collide");
    }

    #[test]
    fn plugins_metadata_key_is_carried_only_when_non_empty() {
        let mut metadata = ShareMetadata::default();
        metadata.titles.insert(7, "Terminal".to_string());
        let encoded = encode_window_metadata(&metadata);
        let root: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert!(
            root.get(PETAL_PLUGINS_METADATA_KEY).is_none(),
            "empty plugins map is omitted"
        );

        metadata.plugins.insert(
            "petal.reactions".to_string(),
            serde_json::json!({ "v": "1.0.0", "src": "builtin" }),
        );
        let encoded = encode_window_metadata(&metadata);
        let root: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            root[PETAL_PLUGINS_METADATA_KEY]["petal.reactions"]["src"],
            serde_json::Value::String("builtin".into())
        );
        assert_eq!(
            shared_window_title_from_metadata(&encoded, 7).as_deref(),
            Some("Terminal"),
            "other keys still round-trip beside plugins"
        );
    }

    #[test]
    fn shared_window_title_metadata_map_distinguishes_active_and_cleared_shares() {
        let mut metadata = ShareMetadata::default();
        metadata.titles.insert(7, "Terminal".to_string());
        assert!(has_shared_window_title_metadata(&encode_window_metadata(
            &metadata
        )));

        metadata.titles.remove(&7);
        let cleared = encode_window_metadata(&metadata);
        assert!(has_shared_window_title_metadata(&cleared));
        assert_eq!(shared_window_title_from_metadata(&cleared, 7), None);

        assert!(!has_shared_window_title_metadata("{}"));
        assert!(!has_shared_window_title_metadata("not json"));
    }

    #[test]
    fn shared_window_title_round_trips_through_participant_metadata() {
        let mut metadata = ShareMetadata::default();
        metadata.identity_palette_index = Some(2);
        metadata.titles.insert(4242, "SPEC.md - Petal".to_string());
        metadata.titles.insert(7, "Terminal".to_string());
        metadata.scales.insert(4242, 1.6);
        metadata.urls.insert(
            4242,
            "https://example.com/spec?token=secret#section".to_string(),
        );
        metadata
            .color_profiles
            .insert(4242, VideoColorProfile::SRGB_BT709_FULL);
        metadata
            .color_profiles
            .insert(7, VideoColorProfile::BT601_VIDEO);
        metadata.kinds.insert(4242, SharedSourceKind::DisplayRegion);
        metadata.regions.insert(
            4242,
            SharedRegionDescriptor {
                display_id: 7,
                x: 10.0,
                y: 20.0,
                width: 640.0,
                height: 480.0,
                display_local_x: 30.0,
                display_local_y: 40.0,
                display_local_width: 640.0,
                display_local_height: 480.0,
                physical_width: 1280,
                physical_height: 960,
                scale: 2.0,
                generation: 3,
            },
        );

        let metadata = encode_window_metadata(&metadata);

        assert_eq!(
            shared_window_title_from_metadata(&metadata, 4242),
            Some("SPEC.md - Petal".to_string())
        );
        assert_eq!(
            shared_window_scale_from_metadata(&metadata, 4242),
            Some(1.6)
        );
        assert_eq!(
            shared_window_title_from_metadata(&metadata, 7),
            Some("Terminal".to_string())
        );
        assert_eq!(
            shared_window_url_from_metadata(&metadata, 4242),
            Some("https://example.com/spec".to_string())
        );
        assert_eq!(
            shared_window_color_profile_from_metadata(&metadata, 4242),
            Some(VideoColorProfile::SRGB_BT709_FULL)
        );
        assert_eq!(
            shared_window_color_profile_from_metadata(&metadata, 7),
            Some(VideoColorProfile::BT601_VIDEO)
        );
        assert_eq!(
            shared_window_kind_from_metadata(&metadata, 4242),
            SharedSourceKind::DisplayRegion
        );
        assert_eq!(
            shared_window_region_physical_size_from_metadata(&metadata, 4242),
            Some((1280, 960))
        );
        let region = serde_json::from_str::<serde_json::Value>(&metadata).unwrap()
            [PETAL_WINDOW_REGIONS_METADATA_KEY]["4242"]
            .clone();
        assert_eq!(region["displayLocalX"], 30.0);
        assert_eq!(region["displayLocalY"], 40.0);
        assert_eq!(region["displayLocalWidth"], 640.0);
        assert_eq!(region["displayLocalHeight"], 480.0);
        assert_eq!(identity_palette_index_from_metadata(&metadata), Some(2));
        assert_eq!(
            shared_window_kind_from_metadata(&metadata, 7),
            SharedSourceKind::Window
        );
        assert_eq!(shared_window_title_from_metadata(&metadata, 999), None);
        assert_eq!(
            shared_window_color_profile_from_metadata(&metadata, 999),
            None
        );
    }

    #[test]
    fn display_control_mode_defaults_to_full_control_when_metadata_is_missing() {
        let display = r#"{"petalWindowKinds":{"7":"display"}}"#;
        assert_eq!(
            shared_window_control_mode_from_metadata(display, 7),
            crate::remote_control_core::RemoteControlMode::FullControl
        );
        let window = r#"{"petalWindowKinds":{"7":"window"}}"#;
        assert_eq!(
            shared_window_control_mode_from_metadata(window, 7),
            crate::remote_control_core::RemoteControlMode::CursorPreserving
        );
    }

    #[test]
    fn identity_palette_metadata_matches_shared_contract_fixture() {
        let fixture = contract_fixture().identity_palette_metadata;
        assert_eq!(
            identity_palette_index_from_metadata(&fixture.metadata),
            Some(fixture.palette_index)
        );
        assert_eq!(
            shared_window_kind_from_metadata(&fixture.metadata, fixture.window_id),
            SharedSourceKind::Display
        );
    }

    #[test]
    fn window_z_order_round_trips_through_participant_metadata_and_merges_non_destructively() {
        let mut metadata = ShareMetadata::default();
        metadata.titles.insert(42, "SPEC.md - Petal".to_string());
        metadata.window_order = vec![42, 7, 99];

        let encoded = encode_window_metadata(&metadata);

        assert_eq!(
            shared_window_z_order_from_metadata(&encoded),
            Some(vec![42, 7, 99])
        );
        assert_eq!(shared_window_z_rank_from_metadata(&encoded, 42), Some(0));
        assert_eq!(shared_window_z_rank_from_metadata(&encoded, 7), Some(1));
        assert_eq!(shared_window_z_rank_from_metadata(&encoded, 99), Some(2));
        assert_eq!(shared_window_z_rank_from_metadata(&encoded, 12345), None);
        // The merge-preserving contract (docs/CONTRACTS.md): an unrelated key
        // published earlier must survive encoding the z-order alongside it.
        assert_eq!(
            shared_window_title_from_metadata(&encoded, 42),
            Some("SPEC.md - Petal".to_string())
        );
    }

    #[test]
    fn window_z_order_metadata_matches_shared_contract_fixture() {
        let fixture = contract_fixture().window_z_order_metadata;
        assert_eq!(
            shared_window_z_order_from_metadata(&fixture.metadata),
            Some(fixture.ordered_window_ids.clone())
        );
        assert_eq!(
            shared_window_z_rank_from_metadata(&fixture.metadata, fixture.frontmost_window_id),
            Some(0)
        );
        assert_eq!(
            shared_window_z_rank_from_metadata(&fixture.metadata, fixture.middle_window_id),
            Some(1)
        );
        assert_eq!(
            shared_window_z_rank_from_metadata(&fixture.metadata, fixture.backmost_window_id),
            Some(2)
        );
        assert_eq!(
            shared_window_z_rank_from_metadata(&fixture.metadata, fixture.missing_window_id),
            None
        );
    }

    #[test]
    fn window_z_order_metadata_is_absent_for_an_older_sharer() {
        // An older sharer's metadata never carries the key at all -- this
        // must decode as None (no rank data), not as Some(vec![]).
        assert_eq!(
            shared_window_z_order_from_metadata(r#"{"petalWindowKinds":{"42":"window"}}"#),
            None
        );
        assert_eq!(shared_window_z_rank_from_metadata("{}", 42), None);
        assert_eq!(shared_window_z_order_from_metadata("not json"), None);
    }

    #[test]
    fn window_z_order_metadata_rejects_malformed_entries() {
        assert_eq!(
            shared_window_z_order_from_metadata(r#"{"petalWindowZOrder":"not-an-array"}"#),
            None
        );
        assert_eq!(
            shared_window_z_order_from_metadata(r#"{"petalWindowZOrder":[42,-1,99]}"#),
            None
        );
        assert_eq!(
            shared_window_z_order_from_metadata(r#"{"petalWindowZOrder":[42,"seven",99]}"#),
            None
        );
        // An explicitly-published empty order (nothing currently shared) is
        // valid and distinct from "key absent".
        assert_eq!(
            shared_window_z_order_from_metadata(r#"{"petalWindowZOrder":[]}"#),
            Some(vec![])
        );
    }

    #[test]
    fn window_z_order_republishes_only_when_the_order_actually_changes() {
        let mut metadata = ShareMetadata::default();

        // First publish of a real order is a change.
        assert_eq!(
            stage_shared_window_order(&mut metadata, vec![42, 7]),
            Some(vec![42, 7])
        );
        assert_eq!(metadata.window_order, vec![42, 7]);

        // Same order again (e.g. an unrelated unshared-window reshuffle
        // elsewhere on screen that doesn't touch the shared subset) must be
        // a no-op -- no republish.
        assert_eq!(stage_shared_window_order(&mut metadata, vec![42, 7]), None);
        assert_eq!(metadata.window_order, vec![42, 7]);

        // The shared subset's own order changing IS a change.
        assert_eq!(
            stage_shared_window_order(&mut metadata, vec![7, 42]),
            Some(vec![7, 42])
        );
        assert_eq!(metadata.window_order, vec![7, 42]);

        // A membership change (window added/removed from the shared subset)
        // is also a change even if it happens to keep a shared prefix.
        assert_eq!(
            stage_shared_window_order(&mut metadata, vec![7, 42, 99]),
            Some(vec![7, 42, 99])
        );
    }

    #[test]
    fn shared_window_scale_metadata_preserves_downscaled_capture_scale() {
        let mut metadata = ShareMetadata::default();
        metadata.scales.insert(4242, 0.64);

        let metadata = encode_window_metadata(&metadata);

        assert_eq!(
            shared_window_scale_from_metadata(&metadata, 4242),
            Some(0.64)
        );
    }

    #[test]
    fn post_unpublish_reshare_cannot_clear_new_generation_metadata() {
        let window_id = 42;
        let old_generation = 7;
        let new_generation = 8;
        let mut metadata = ShareMetadata::default();

        // The old stop completed its SDK unpublish and already decided to
        // clear. Before the actual metadata mutation runs, the same native
        // window is re-shared and publishes its new title generation.
        metadata.titles.insert(window_id, "New title".to_string());
        metadata.generations.insert(window_id, new_generation);
        metadata.scales.insert(window_id, 2.0);

        assert!(!clear_share_metadata_for_generation(
            &mut metadata,
            window_id,
            old_generation,
        ));
        assert_eq!(
            metadata.titles.get(&window_id).map(String::as_str),
            Some("New title")
        );
        assert_eq!(metadata.generations.get(&window_id), Some(&new_generation));
        assert_eq!(metadata.scales.get(&window_id), Some(&2.0));
    }

    #[test]
    fn shared_window_scale_metadata_matches_shared_contract_fixture() {
        let fixture = contract_fixture().source_scale_metadata;
        assert_eq!(
            shared_window_scale_from_metadata(&fixture.metadata, fixture.downscaled_window_id),
            Some(0.64)
        );
        assert_eq!(
            shared_window_scale_from_metadata(&fixture.metadata, fixture.retina_window_id),
            Some(1.5)
        );
        assert_eq!(
            shared_window_scale_from_metadata(&fixture.metadata, fixture.invalid_window_id),
            None
        );
        assert_eq!(
            shared_window_scale_from_metadata(&fixture.metadata, fixture.missing_window_id),
            None
        );
    }

    #[test]
    fn shared_window_title_metadata_ignores_bad_or_blank_values() {
        assert_eq!(shared_window_title_from_metadata("not json", 42), None);
        assert_eq!(
            shared_window_title_from_metadata(r#"{"petalWindowTitles":{"42":"   "}}"#, 42),
            None
        );
        assert_eq!(
            shared_window_title_from_metadata(r#"{"petalWindowTitles":{"42":123}}"#, 42),
            None
        );
        assert_eq!(
            shared_window_url_from_metadata(r#"{"petalWindowUrls":{"42":"file:///tmp/nope"}}"#, 42),
            None
        );
        assert_eq!(
            shared_window_color_profile_from_metadata(
                r#"{"petalWindowColorProfiles":{"42":{"primaries":"bt709","transfer":"srgb","matrix":"made-up","range":"full"}}}"#,
                42
            ),
            None
        );
        assert_eq!(
            shared_window_kind_from_metadata(r#"{"petalWindowKinds":{"42":"screen"}}"#, 42),
            SharedSourceKind::Display
        );
        assert_eq!(
            shared_window_kind_from_metadata(r#"{"petalWindowKinds":{"42":"spaceship"}}"#, 42),
            SharedSourceKind::Window
        );
    }

    #[test]
    fn shared_window_url_metadata_strips_query_and_fragment() {
        let mut metadata = ShareMetadata::default();
        metadata.urls.insert(
            42,
            "https://example.com/docs/path?token=secret#section".to_string(),
        );

        let encoded = encode_window_metadata(&metadata);

        assert_eq!(
            shared_window_url_from_metadata(&encoded, 42),
            Some("https://example.com/docs/path".to_string())
        );
        assert!(!encoded.contains("token=secret"));
        assert!(!encoded.contains("#section"));
    }

    #[test]
    fn shared_window_url_metadata_reader_minimizes_full_urls_from_wire() {
        assert_eq!(
            shared_window_url_from_metadata(
                r#"{"petalWindowUrls":{"42":"https://example.com/docs?token=secret#section"}}"#,
                42
            ),
            Some("https://example.com/docs".to_string())
        );
    }

    // Contract pin (#915): shared/web-harness must minimize the same way
    // native does -- query/fragment stripped, non-http(s) dropped to None.
    // See contracts/petal-contracts.json's `windowUrlMetadata` and
    // web-harness/tests/contracts.test.ts's matching read of the same
    // fixture entry.
    #[test]
    fn window_url_metadata_matches_shared_contract_fixture() {
        let fixture = contract_fixture().window_url_metadata;
        assert_eq!(
            shared_window_url_from_metadata(&fixture.metadata, fixture.plain_window_id),
            Some(fixture.plain_url.clone())
        );
        assert_eq!(
            shared_window_url_from_metadata(&fixture.metadata, fixture.minimized_window_id),
            Some(fixture.minimized_url.clone())
        );
        assert_eq!(
            shared_window_url_from_metadata(&fixture.metadata, fixture.non_http_window_id),
            None
        );
        assert_eq!(
            shared_window_url_from_metadata(&fixture.metadata, fixture.missing_window_id),
            None
        );
    }

    #[test]
    fn share_quality_capture_fps_matches_encoder_tier() {
        // #907/#383: dropped from 60 -> 30. 60fps on the top rung was
        // cosmetic for this product's content and directly inflated the
        // top-rung bitrate ask that starved on a constrained link.
        let expected_full_fps = 30;
        assert_eq!(ShareQuality::Full.capture_fps(), expected_full_fps);
        assert_eq!(ShareQuality::Reduced.capture_fps(), 4);

        assert_eq!(
            ShareQuality::Full.video_encoding(1280, 720).max_framerate,
            expected_full_fps as f64
        );
        assert_eq!(
            ShareQuality::Reduced
                .video_encoding(1280, 720)
                .max_framerate,
            4.0
        );
    }

    #[test]
    fn full_window_publish_options_cover_every_share_ladder() {
        for (ladder, expected_simulcast, expected_layers) in [
            (
                FullShareSimulcastLadder::Legacy,
                true,
                vec![(480, 270, 625_000, 15.0), (960, 540, 1_250_000, 30.0)],
            ),
            (
                FullShareSimulcastLadder::LegacyBottom30,
                true,
                vec![(480, 270, 625_000, 30.0), (960, 540, 1_250_000, 30.0)],
            ),
            (
                FullShareSimulcastLadder::Raised,
                true,
                vec![(960, 540, 1_250_000, 30.0), (1440, 810, 2_812_500, 30.0)],
            ),
            (
                FullShareSimulcastLadder::TwoRung,
                true,
                vec![(
                    EXPECTED_TWO_RUNG_LOWER_SIZE.0,
                    EXPECTED_TWO_RUNG_LOWER_SIZE.1,
                    EXPECTED_TWO_RUNG_LOWER_BPS,
                    30.0,
                )],
            ),
            (FullShareSimulcastLadder::HighOnly, false, vec![]),
            (FullShareSimulcastLadder::ReducedQ, true, vec![(960, 540, 400_000, 30.0)]),
        ] {
            let options = window_publish_options(1920, 1080, ShareQuality::Full, ladder);

            // Pure web/native parity contract: screen content keeps its
            // source-sized top rung and 30fps cadence; the default ladder's
            // adaptive rung is half-resolution.
            assert_eq!(options.source, TrackSource::Screenshare);
            assert_eq!(options.video_codec, VideoCodec::H264);
            assert_eq!(options.video_encoder, select_encoder_backend(false));
            assert_eq!(
                options.h264_profile_preference,
                H264ProfilePreference::HighFirst
            );
            assert!(!options.preconnect_buffer);
            assert!(options.frame_metadata_features.user_timestamp);
            assert!(options.frame_metadata_features.frame_id);
            assert_eq!(options.simulcast, expected_simulcast);

            let full_encoding = options
                .video_encoding
                .as_ref()
                .expect("full share must keep an explicit top-layer ceiling");
            // The raw top ceiling is budgeted with the lower rungs so the
            // combined ask matches the web contract's 8 Mbps top plus
            // 1.25 Mbps half-resolution lower layer on the default ladder.
            let expected_top: u64 = match ladder {
                FullShareSimulcastLadder::Legacy | FullShareSimulcastLadder::LegacyBottom30 => {
                    EXPECTED_LEGACY_TOP_BPS
                }
                FullShareSimulcastLadder::Raised => EXPECTED_RAISED_TOP_BPS,
                FullShareSimulcastLadder::TwoRung => EXPECTED_TWO_RUNG_TOP_BPS,
                FullShareSimulcastLadder::HighOnly | FullShareSimulcastLadder::ReducedQ => {
                    EXPECTED_HALF_BUDGETED_TOP_BPS
                }
            };
            assert_eq!(full_encoding.max_bitrate, expected_top, "{ladder:?}");
            assert_eq!(full_encoding.max_framerate, 30.0);

            // Every ladder's combined ask must fit the budget it was computed
            // against; only the top rung's own ceiling may bind earlier.
            let lower_sum: u64 = options
                .simulcast_layers
                .as_ref()
                .map_or(0, |layers| layers.iter().map(|l| l.encoding.max_bitrate).sum());
            assert!(
                lower_sum + full_encoding.max_bitrate <= FULL_SIMULCAST_TOTAL_BUDGET_BPS,
                "{ladder:?} asks more than the total budget"
            );

            let layers = options.simulcast_layers.as_ref();
            assert_eq!(layers.map_or(0, Vec::len), expected_layers.len(), "{ladder:?}");
            for (layer, (width, height, bitrate, fps)) in layers.into_iter().flatten().zip(expected_layers) {
                assert_eq!(layer.width, width, "{ladder:?}");
                assert_eq!(layer.height, height, "{ladder:?}");
                assert_eq!(layer.encoding.max_bitrate, bitrate, "{ladder:?}");
                assert_eq!(layer.encoding.max_framerate, fps, "{ladder:?}");
            }
        }
    }

    #[test]
    fn display_region_publish_options_use_one_native_geometry_layer() {
        let options = window_publish_options_for_region(
            752,
            852,
            ShareQuality::Full,
            FullShareSimulcastLadder::TwoRung,
            true,
            false,
            None,
        );
        assert!(!options.simulcast);
        assert!(options.simulcast_layers.is_none());
        let log = full_share_ladder_log(FullShareSimulcastLadder::TwoRung, 752, 852, &options);
        assert!(log.contains("rid=native 752x852"));
        assert!(options.frame_metadata_features.user_timestamp);
        assert!(options.frame_metadata_features.frame_id);
    }

    #[test]
    fn share_quality_video_encoding_scales_bitrate_with_pixels_and_fps() {
        // #907: one formula on both platforms now -- h_bps = 0.18 bpp/frame
        // * pixels * max_framerate, clamped to [4, 16] Mbps (2026-08-12;
        // raised from 0.13 after the encoder-stats diagnostic showed a
        // 1215x719 share at ~4Mbps/QP 26 — 'readable, not crisp' — per the
        // crispness C2 lever). These are the RAW, pre-budget values that
        // `video_encoding` returns; `budgeted_top_bitrate` (exercised by
        // `full_window_publish_options_cover_every_share_ladder` and
        // `layer_parameters`) applies the total-ladder-budget clamp on top
        // of this. Full now runs at capture_fps()=30 (#907/#383), half the
        // values this formula produced at 60.
        assert_eq!(
            ShareQuality::Full.video_encoding(1280, 720).max_bitrate,
            4_976_640
        );
        assert_eq!(
            ShareQuality::Full.video_encoding(1708, 732).max_bitrate,
            6_751_382
        );
        assert_eq!(
            ShareQuality::Full.video_encoding(1920, 1080).max_bitrate,
            11_197_440
        );
        assert_eq!(
            ShareQuality::Full.video_encoding(2560, 1440).max_bitrate,
            16_000_000
        );
        assert_eq!(
            ShareQuality::Full.video_encoding(3840, 2160).max_bitrate,
            16_000_000
        );
        // A small share floors at the 4 Mbps minimum.
        assert_eq!(
            ShareQuality::Full.video_encoding(502, 735).max_bitrate,
            4_000_000
        );
        // Reduced still runs at capture_fps()=4 (unaffected by the Full-only
        // fps change) -> the formula yields ~5.97 Mbps for 4K, halved by the
        // Reduced branch.
        assert_eq!(
            ShareQuality::Reduced.video_encoding(3840, 2160).max_bitrate,
            2_985_984
        );
    }

    #[test]
    fn full_share_simulcast_half_layer_bitrate_scales_with_source_resolution() {
        let hd_options = window_publish_options(
            1920,
            1080,
            ShareQuality::Full,
            FullShareSimulcastLadder::Legacy,
        );
        let uhd_options = window_publish_options(
            3840,
            2160,
            ShareQuality::Full,
            FullShareSimulcastLadder::Legacy,
        );

        let hd_half = &hd_options
            .simulcast_layers
            .as_ref()
            .expect("1080p full share must provide explicit simulcast layers")[1];
        let uhd_half = &uhd_options
            .simulcast_layers
            .as_ref()
            .expect("4K full share must provide explicit simulcast layers")[1];
        let uhd_top = uhd_options
            .video_encoding
            .as_ref()
            .expect("4K full share must keep an explicit top-layer ceiling");

        assert_eq!(hd_half.encoding.max_bitrate, 1_250_000);
        assert_eq!(uhd_half.width, 1920);
        assert_eq!(uhd_half.height, 1080);
        // #409: macOS scales the 4K lower rungs below the top (see
        // `EXPECTED_4K_LEGACY_TOP_BPS`); Windows' ladder was already ordered.
        assert_eq!(
            uhd_half.encoding.max_bitrate,
            if cfg!(target_os = "windows") {
                5_000_000
            } else {
                3_111_111
            }
        );
        assert!(
            uhd_half.encoding.max_bitrate > hd_half.encoding.max_bitrate,
            "4K shares need a stronger half-res layer than 1080p shares"
        );
        // #907: 4K's Legacy ladder asks 625,000 + 5,000,000 = 5,625,000 from
        // its OWN lower rungs. #409: on macOS that left the top rung at
        // 2,375,000, below the half rung -- an "accepted 4K-class limitation"
        // that a 2x Retina Mac hit on nearly every window. The lower rungs now
        // give way instead, and the total still fits the budget.
        assert_eq!(uhd_top.max_bitrate, EXPECTED_4K_LEGACY_TOP_BPS);
        assert!(uhd_top.max_bitrate > uhd_half.encoding.max_bitrate);
        let uhd_lower_total: u64 = uhd_options
            .simulcast_layers
            .as_ref()
            .unwrap()
            .iter()
            .map(|layer| layer.encoding.max_bitrate)
            .sum();
        assert!(uhd_lower_total + uhd_top.max_bitrate <= FULL_SIMULCAST_TOTAL_BUDGET_BPS);
    }

    // ---- #409: lower rungs never out-ask the top rung -----------------------

    const ALL_FULL_SHARE_LADDERS: [FullShareSimulcastLadder; 6] = [
        FullShareSimulcastLadder::Legacy,
        FullShareSimulcastLadder::LegacyBottom30,
        FullShareSimulcastLadder::Raised,
        FullShareSimulcastLadder::TwoRung,
        FullShareSimulcastLadder::HighOnly,
        FullShareSimulcastLadder::ReducedQ,
    ];

    /// Every source from 1512x949 (a 1x MacBook Air window) to 3200x2582,
    /// on a grid, plus the exact sizes the field logs recorded.
    fn retina_class_source_sizes() -> Vec<(u32, u32)> {
        let mut sizes = vec![
            (1512, 949),
            (1920, 1080),
            (2560, 1820),
            (3024, 1538),
            (3024, 1734),
            (3024, 1964),
            (3024, 2582),
            (3200, 2276),
            (3200, 2582),
        ];
        for width in (1512..=3200).step_by(48) {
            for height in (949..=2582).step_by(48) {
                sizes.push((width, height));
            }
        }
        sizes
    }

    fn assert_ordered_ceilings(lower: &[u64], top: u64, context: &str) {
        for (index, bitrate) in lower.iter().enumerate() {
            assert!(
                *bitrate < top,
                "{context}: lower rung {index} asks {bitrate} >= top {top} (lower={lower:?})"
            );
        }
        for pair in lower.windows(2) {
            assert!(pair[0] <= pair[1], "{context}: lower rungs out of order {lower:?}");
        }
        // The #907 total-budget invariant still holds alongside the ordering.
        assert!(
            lower.iter().sum::<u64>() + top <= FULL_SIMULCAST_TOTAL_BUDGET_BPS,
            "{context}: ladder exceeds the total budget (lower={lower:?} top={top})"
        );
    }

    #[test]
    fn full_share_ladder_ceilings_are_monotonic_in_resolution_for_retina_sources() {
        for (width, height) in retina_class_source_sizes() {
            for ladder in ALL_FULL_SHARE_LADDERS {
                for quality in [ShareQuality::Full, ShareQuality::Reduced] {
                    let context = format!("{width}x{height} {ladder:?} {quality:?}");
                    let options = window_publish_options(width, height, quality, ladder);
                    let top = options
                        .video_encoding
                        .as_ref()
                        .expect("a full share keeps an explicit top ceiling")
                        .max_bitrate;
                    let lower: Vec<u64> = options
                        .simulcast_layers
                        .iter()
                        .flatten()
                        .map(|layer| layer.encoding.max_bitrate)
                        .collect();
                    assert_ordered_ceilings(&lower, top, &format!("publish {context}"));

                    // The live quality-switch path must agree on the ordering.
                    let updates = quality.layer_parameters(width, height, ladder);
                    let (top_update, lower_updates) =
                        updates.split_last().expect("at least the top rung");
                    let lower: Vec<u64> =
                        lower_updates.iter().map(|update| update.max_bitrate).collect();
                    assert_ordered_ceilings(
                        &lower,
                        top_update.max_bitrate,
                        &format!("layer_parameters {context}"),
                    );
                }
            }
        }
    }

    #[test]
    fn retina_two_rung_ladder_is_no_longer_inverted() {
        // The field ladder: `rid=q 2400x1707 6000000bps; rid=h 3200x2276
        // 2000000bps`, and after the receiver cap `rid=q 1920x1365 6Mbps;
        // rid=h 2560x1820 2Mbps`. On macOS the default `TwoRung` now
        // publishes q at 7/16 of the budget and h at the remaining 9/16.
        for (width, height) in [(3200, 2276), (2560, 1820), (3024, 1734)] {
            let options = window_publish_options(
                width,
                height,
                ShareQuality::Full,
                FullShareSimulcastLadder::TwoRung,
            );
            let q = options.simulcast_layers.as_ref().unwrap()[0].encoding.max_bitrate;
            let h = options.video_encoding.as_ref().unwrap().max_bitrate;
            assert!(q < h, "{width}x{height}: q={q} h={h}");
            if cfg!(not(target_os = "windows")) {
                assert_eq!((q, h), (3_500_000, 4_500_000), "{width}x{height}");
            }
        }
    }

    #[test]
    fn keep_lower_rungs_below_top_leaves_an_ordered_ladder_untouched() {
        // The 1080p two-rung lower rung against its own top: already ordered.
        let mut lower = [EXPECTED_TWO_RUNG_LOWER_BPS];
        keep_lower_rungs_below_top(&mut lower, 11_197_440);
        assert_eq!(lower, [EXPECTED_TWO_RUNG_LOWER_BPS]);
        // A ladder with no lower rungs.
        let mut none: [u64; 0] = [];
        keep_lower_rungs_below_top(&mut none, 16_000_000);
    }

    #[test]
    fn keep_lower_rungs_below_top_scales_an_inverted_ladder_proportionally() {
        let budget_share = FULL_SIMULCAST_TOTAL_BUDGET_BPS * FULL_SIMULCAST_LOWER_RUNGS_SHARE_NUM
            / FULL_SIMULCAST_LOWER_RUNGS_SHARE_DEN;
        // A lower ladder that takes the whole budget on either platform.
        let mut lower = [4_000_000, 12_000_000];
        keep_lower_rungs_below_top(&mut lower, 16_000_000);
        assert_eq!(lower, [budget_share / 4, budget_share * 3 / 4]);
        let top = budgeted_top_bitrate(16_000_000, lower.iter().sum());
        assert!(lower.iter().all(|bitrate| *bitrate < top), "{lower:?} top={top}");
        // A small raw top binds the cap too: lower stays under it.
        let mut lower = [6_000_000];
        keep_lower_rungs_below_top(&mut lower, 2_000_000);
        assert_eq!(lower, [1_500_000]);
        assert!(lower[0] < budgeted_top_bitrate(2_000_000, lower[0]));
    }


    // ---- #907: total-ladder-budget clamp -----------------------------------
    //
    // The field incident: a two-rung ladder asked 2.8 + 8.0 = 10.8 Mbps on a
    // link that carried 2.6, because each rung's ceiling was computed with no
    // awareness of the other. `budgeted_top_bitrate` closes that gap.

    #[test]
    fn budgeted_top_bitrate_fits_inside_the_total_budget_when_room_allows() {
        // The two-rung 1080p lower rung, plus whatever the top rung gets, must
        // fit the budget. On the web-parity budget the top is the web-shaped
        // 8,000,000; on Windows' raised budget the top rung's own 0.18 bpp
        // ceiling binds first and the budget is left with slack.
        let top = budgeted_top_bitrate(11_197_440, EXPECTED_TWO_RUNG_LOWER_BPS);
        assert_eq!(top, EXPECTED_TWO_RUNG_TOP_BPS);
        assert!(top + EXPECTED_TWO_RUNG_LOWER_BPS <= FULL_SIMULCAST_TOTAL_BUDGET_BPS);
    }

    #[test]
    fn budgeted_top_bitrate_never_raises_a_naturally_small_top_rung() {
        // The small-share case the bpp formula itself was written for
        // (#907's step 5): plenty of budget is left over, but the top rung
        // must never be inflated beyond its own raw ceiling.
        assert_eq!(budgeted_top_bitrate(4_000_000, 400_000), 4_000_000);
    }

    #[test]
    fn budgeted_top_bitrate_floors_at_the_budgeted_minimum() {
        // Lower rungs alone already consume the whole budget -- on either
        // platform's budget -- so the top still gets a usable floor rather
        // than being squeezed toward zero.
        assert_eq!(budgeted_top_bitrate(16_000_000, 14_000_000), 1_500_000);
        assert_eq!(budgeted_top_bitrate(16_000_000, 13_000_000), 1_500_000);
        assert_eq!(budgeted_top_bitrate(16_000_000, 12_000_000), 1_500_000);
    }

    #[test]
    fn budgeted_top_bitrate_can_land_below_a_lower_rungs_own_ceiling() {
        // The top may be below a large lower rung; preserving the combined
        // budget is more important than static layer ordering. The input is one
        // the top of a bigger ladder cannot reach on either platform's budget.
        let top = budgeted_top_bitrate(16_000_000, 9_000_000);
        assert_eq!(
            top,
            if cfg!(target_os = "windows") {
                4_000_000
            } else {
                FULL_SIMULCAST_TOP_BUDGETED_MIN_BITRATE_BPS
            }
        );
        assert!(top < 9_000_000);
        assert!(top >= FULL_SIMULCAST_TOP_BUDGETED_MIN_BITRATE_BPS);
    }

    #[test]
    fn full_share_ladder_total_ask_matches_the_web_default_shape() {
        // The default 1080p ladder is a source-sized top plus a half-resolution
        // lower layer. Both platforms' budgets now leave the top rung its own
        // raw ceiling, and the combined ask must still fit the budget.
        let options = window_publish_options(
            1920,
            1080,
            ShareQuality::Full,
            FullShareSimulcastLadder::TwoRung,
        );
        let layers = options
            .simulcast_layers
            .as_ref()
            .expect("full share must provide explicit simulcast layers");
        let lower_sum: u64 = layers.iter().map(|l| l.encoding.max_bitrate).sum();
        let top = options
            .video_encoding
            .as_ref()
            .expect("full share must keep an explicit top-layer ceiling");
        assert_eq!(lower_sum, EXPECTED_TWO_RUNG_LOWER_BPS);
        assert_eq!(top.max_bitrate, EXPECTED_TWO_RUNG_TOP_BPS);
        assert!(
            lower_sum + top.max_bitrate <= FULL_SIMULCAST_TOTAL_BUDGET_BPS,
            "the default ladder must not ask more than the total budget"
        );
    }

    // ---- #907 step 2/7: top-rung starvation guard --------------------------

    // ---- #427: the wedged-encoder recovery chain -----------------------

    fn wedged_sample() -> EncoderOutputSample {
        EncoderOutputSample {
            frames_pushed: 150,
            frames_encoded: 0,
            target_bitrate_bps: 3_000_000.0,
            frames_per_second: 0.0,
        }
    }

    fn unfunded_sample() -> EncoderOutputSample {
        EncoderOutputSample {
            frames_pushed: 150,
            frames_encoded: 0,
            target_bitrate_bps: 0.0,
            frames_per_second: 0.0,
        }
    }

    fn encoding_sample(frames: u64) -> EncoderOutputSample {
        EncoderOutputSample {
            frames_pushed: 150,
            frames_encoded: frames,
            target_bitrate_bps: 3_000_000.0,
            frames_per_second: 30.0,
        }
    }

    /// Drives `apply_encoder_wedge_guard_sample` -- the SAME function
    /// production calls -- and records every recovery step the guard would
    /// ask the session for. Only the session-owned republish is substituted.
    struct WedgeHarness {
        guard: EncoderWedgeGuard,
        requested: Vec<EncoderRecoveryStep>,
        action_wired: bool,
        probes: u32,
    }

    impl WedgeHarness {
        fn new() -> Self {
            Self {
                guard: EncoderWedgeGuard::default(),
                requested: Vec::new(),
                action_wired: true,
                probes: 0,
            }
        }

        fn with_steps_used(steps_used: u32) -> Self {
            Self {
                guard: EncoderWedgeGuard {
                    recovery_steps: steps_used,
                    ..EncoderWedgeGuard::default()
                },
                requested: Vec::new(),
                action_wired: true,
                probes: 0,
            }
        }

        /// The guard production builds for a publication from its recovery.
        fn for_recovery(recovery: &EncoderWedgeRecovery) -> Self {
            Self {
                guard: EncoderWedgeGuard::for_publication(Some(recovery)),
                requested: Vec::new(),
                action_wired: true,
                probes: 0,
            }
        }

        fn poll(&mut self, sample: EncoderOutputSample) {
            let requested = &mut self.requested;
            let wired = self.action_wired;
            let mut request = |step: EncoderRecoveryStep| {
                requested.push(step);
                wired
            };
            let probes = &mut self.probes;
            let mut probe = || {
                *probes += 1;
                true
            };
            apply_encoder_wedge_guard_sample(&mut self.guard, sample, &mut request, &mut probe);
        }

        fn poll_n(&mut self, n: u32, sample: EncoderOutputSample) {
            for _ in 0..n {
                self.poll(sample);
            }
        }
    }

    fn take_wedge_reports() -> Vec<crate::logging::SentryDiagnosticEvent> {
        ENCODER_WEDGE_REPORTS.with(|reports| std::mem::take(&mut *reports.borrow_mut()))
    }

    #[test]
    fn encoder_wedge_reports_the_first_action_and_the_exhaustion_to_sentry() {
        use crate::logging::{EncoderWedgeDiagnostic, SentryDiagnosticEvent};
        take_wedge_reports();
        let mut harness = WedgeHarness::new();
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 3, wedged_sample());
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 2, wedged_sample());
        assert_eq!(
            take_wedge_reports(),
            vec![
                SentryDiagnosticEvent::EncoderWedged(EncoderWedgeDiagnostic {
                    action: EncoderWedgeActionTag::Republish,
                }),
                SentryDiagnosticEvent::EncoderWedgeExhausted(EncoderWedgeDiagnostic {
                    action: EncoderWedgeActionTag::Exhausted,
                }),
            ],
            "one report for the first step, one for exhaustion, nothing for the software step or after"
        );

        let mut unwired = WedgeHarness::new();
        unwired.action_wired = false;
        unwired.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES, wedged_sample());
        assert_eq!(
            take_wedge_reports(),
            vec![SentryDiagnosticEvent::EncoderWedged(EncoderWedgeDiagnostic {
                action: EncoderWedgeActionTag::NotWired,
            })]
        );
    }

    #[test]
    fn encoder_wedge_log_lines_never_become_sentry_events() {
        // PETAL-DESKTOP-48..58: error! lines with kbps in the text opened ~25
        // Sentry issues for one wedge. The lines must stay breadcrumbs.
        for kbps in [100.0, 732_000.0, 3_000_000.0] {
            let sample = EncoderOutputSample {
                target_bitrate_bps: kbps,
                ..wedged_sample()
            };
            for (level, line) in [
                encoder_wedge_not_wired_log_line(sample, EncoderRecoveryStep::Republish),
                encoder_wedge_not_wired_log_line(sample, EncoderRecoveryStep::FallBackToSoftware),
                encoder_wedge_exhausted_log_line(sample),
            ] {
                let metadata = log::Metadata::builder()
                    .level(level)
                    .target(module_path!())
                    .build();
                let filter = crate::logging::sentry_log_filter(&metadata);
                assert!(
                    !filter.intersects(
                        sentry_log::LogFilter::Event | sentry_log::LogFilter::Exception
                    ),
                    "wedge line must not open a Sentry event: {line}"
                );
            }
        }
    }

    #[test]
    fn encoder_wedge_structured_events_do_not_depend_on_bitrate() {
        // The structured event is the one Sentry signal; its payload has no
        // bitrate, so every kbps value shares one fingerprint.
        take_wedge_reports();
        let mut reports = Vec::new();
        for kbps in [100_000.0, 732_000.0, 3_000_000.0] {
            let mut harness = WedgeHarness::new();
            harness.poll_n(
                ENCODER_WEDGE_TRIGGER_SAMPLES * 3,
                EncoderOutputSample { target_bitrate_bps: kbps, ..wedged_sample() },
            );
            reports.extend(take_wedge_reports());
        }
        assert_eq!(reports.len(), 6);
        let fingerprints: std::collections::HashSet<_> = reports
            .iter()
            .map(|r| {
                crate::logging::build_sentry_diagnostic_event(r.clone(), "1")
                    .fingerprint
                    .iter()
                    .map(|part| part.to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(fingerprints.len(), 2, "one fingerprint per event name, not per kbps");
    }

    /// Polls through the same sample builder the stats loop uses.
    fn poll_from_counters(harness: &mut WedgeHarness, pushed_per_poll: u64, encoded_per_poll: u64, polls: u32) {
        let mut pushed_total = 0u64;
        let mut pushed_prev = 0u64;
        for _ in 0..polls {
            pushed_total += pushed_per_poll;
            let sample = encoder_output_sample_for_poll(
                pushed_total,
                &mut pushed_prev,
                encoded_per_poll,
                3_000_000.0,
                if encoded_per_poll == 0 { 0.0 } else { 30.0 },
            );
            harness.poll(sample);
        }
    }

    #[test]
    fn encoder_wedge_needs_input_before_it_counts() {
        // Minimized window: pump_pushed=0 x3 read as a wedge and republished
        // a healthy share (#427, Windows field logs).
        take_wedge_reports();
        let mut no_input = WedgeHarness::new();
        poll_from_counters(&mut no_input, 0, 0, ENCODER_WEDGE_TRIGGER_SAMPLES * 4);
        assert!(no_input.requested.is_empty(), "no input must not recover");
        assert!(take_wedge_reports().is_empty(), "no input must not report");
        assert_eq!(no_input.guard.recovery_steps, 0);

        // Static window: idle re-push (~2 frames / 5s) with zero output is wedged.
        let mut idle_repush = WedgeHarness::new();
        poll_from_counters(&mut idle_repush, 2, 0, ENCODER_WEDGE_TRIGGER_SAMPLES);
        assert_eq!(idle_repush.requested, vec![EncoderRecoveryStep::Republish]);

        // Normal: input and output.
        let mut normal = WedgeHarness::new();
        poll_from_counters(&mut normal, 150, 150, ENCODER_WEDGE_TRIGGER_SAMPLES * 4);
        assert!(normal.requested.is_empty());
        take_wedge_reports();
    }

    #[test]
    fn a_software_pinned_publication_probes_the_hardware_encoder_once_after_healthy_polls() {
        // #528: a false-positive wedge pinned the share to software for its
        // whole life. A publication carrying the share's probe asks for it
        // once, after a full healthy window of REAL encoder output.
        let probe = || {
            EncoderWedgeRecovery::new(2, |_| {})
                .with_hardware_probe(Arc::new(|| {}), Arc::new(AtomicU32::new(0)))
        };
        let mut armed = WedgeHarness::for_recovery(&probe());
        armed.poll_n(ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES - 1, encoding_sample(150));
        assert_eq!(armed.probes, 0, "not before the healthy window is complete");
        armed.poll(encoding_sample(150));
        assert_eq!(armed.probes, 1);
        armed.poll_n(ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES * 2, encoding_sample(150));
        assert_eq!(armed.probes, 1, "one probe per publication");
        assert!(armed.requested.is_empty());

        // Idle and unfunded polls prove nothing; a wedged poll restarts it.
        let mut interrupted = WedgeHarness::for_recovery(&probe());
        interrupted.poll_n(ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES - 1, encoding_sample(150));
        interrupted.poll_n(10, unfunded_sample());
        poll_from_counters(&mut interrupted, 0, 0, 10);
        interrupted.poll(wedged_sample());
        interrupted.poll_n(ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES - 1, encoding_sample(150));
        assert_eq!(interrupted.probes, 0, "a wedged poll restarts the healthy window");
        interrupted.poll(encoding_sample(150));
        assert_eq!(interrupted.probes, 1);

        // No probe attached (hardware publication, or the probe is spent).
        let mut unarmed = WedgeHarness::for_recovery(&EncoderWedgeRecovery::new(2, |_| {}));
        unarmed.poll_n(ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES * 3, encoding_sample(150));
        assert_eq!(unarmed.probes, 0);
    }

    #[test]
    fn the_probe_window_survives_a_republish_of_the_software_share() {
        // #528: a quality/resize republish must not restart the healthy window,
        // or a share republished every few minutes would never be probed.
        let healthy = Arc::new(AtomicU32::new(0));
        let probe = || {
            EncoderWedgeRecovery::new(2, |_| {})
                .with_hardware_probe(Arc::new(|| {}), healthy.clone())
        };
        let mut before = WedgeHarness::for_recovery(&probe());
        before.poll_n(ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES - 1, encoding_sample(150));
        let mut after = WedgeHarness::for_recovery(&probe());
        after.poll(encoding_sample(150));
        assert_eq!((before.probes, after.probes), (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_last_recovery_step_and_the_live_guard_report_exhaustion_once() {
        // #528: #527's RecoveryRepublishFailed report and the still-live wedged
        // publication's guard both reported exhaustion for one share.
        use crate::logging::{EncoderWedgeDiagnostic, SentryDiagnosticEvent};
        use WedgeRecoveryAttempt::*;
        take_wedge_reports();
        let flag = Arc::new(AtomicBool::new(false));
        let result = drive_wedge_recovery_step(
            EncoderRecoveryStep::FallBackToSoftware,
            Some(flag.clone()),
            |_is_retry| async { NotReplaced },
        )
        .await;
        assert_eq!(result, NotReplaced);
        let mut live = WedgeHarness::for_recovery(
            &EncoderWedgeRecovery::new(ENCODER_WEDGE_MAX_RECOVERY_STEPS, |_| {})
                .with_share_exhaustion_flag(flag),
        );
        live.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 2, wedged_sample());
        assert_eq!(
            take_wedge_reports(),
            vec![SentryDiagnosticEvent::EncoderWedgeExhausted(EncoderWedgeDiagnostic {
                action: EncoderWedgeActionTag::RecoveryRepublishFailed,
            })]
        );
    }

    #[test]
    fn a_share_reports_exhaustion_once_across_its_republications() {
        // #528: each republish built a fresh guard with reported_exhausted =
        // false, so an exhausted share re-reported on every republish.
        use crate::logging::{EncoderWedgeDiagnostic, SentryDiagnosticEvent};
        take_wedge_reports();
        let flag = Arc::new(AtomicBool::new(false));
        let exhausted = || {
            EncoderWedgeRecovery::new(ENCODER_WEDGE_MAX_RECOVERY_STEPS, |_| {})
                .with_share_exhaustion_flag(flag.clone())
        };
        let mut first = WedgeHarness::for_recovery(&exhausted());
        first.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 2, wedged_sample());
        let mut republished = WedgeHarness::for_recovery(&exhausted());
        republished.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 2, wedged_sample());
        assert_eq!(
            take_wedge_reports(),
            vec![SentryDiagnosticEvent::EncoderWedgeExhausted(EncoderWedgeDiagnostic {
                action: EncoderWedgeActionTag::Exhausted,
            })],
            "one exhaustion report per share"
        );
        assert!(first.requested.is_empty() && republished.requested.is_empty());
    }

    #[test]
    fn frame_counter_counts_only_frames_the_source_accepted() {
        // The counter's failure mode is silence: stuck at 0, every wedge is
        // gated off as "idle" on every platform.
        let counter = std::sync::atomic::AtomicU64::new(0);
        let timing = |source_accepted| PublishedFrameTiming {
            convert_ms: 0.0,
            capture_frame_return_ms: 0.0,
            capture_age_ms: 0.0,
            frame_id: 1,
            source_accepted,
        };
        note_frame_pushed(&counter, Some(timing(true)));
        note_frame_pushed(&counter, Some(timing(true)));
        note_frame_pushed(&counter, Some(timing(false)));
        note_frame_pushed(&counter, None);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn frame_counter_is_wired_from_both_push_entry_points_to_the_stats_loop() {
        // Needles are built with concat! so this test's own text never matches
        // itself when it scans the file.
        let source = include_str!("publisher.rs");
        let record = concat!("self.record_push_", "outcome(result);");
        assert_eq!(
            source.matches(record).count(),
            2,
            "push_frame and push_nv12 must both record the push outcome"
        );
        let bump = concat!("note_frame_pushed(&self.frames_", "pushed, outcome.ok());");
        assert_eq!(source.matches(bump).count(), 1, "record_push_outcome bumps the counter");
        let clone = concat!("let frames_pushed_for_stats = frames_", "pushed.clone();");
        assert_eq!(source.matches(clone).count(), 1, "stats loop gets a clone of the track's Arc");
        let handed = concat!("track_for_stats,\n                    frames_", "pushed_for_stats,");
        assert_eq!(source.matches(handed).count(), 1, "the clone is passed to the stats loop");
        let ctor = concat!(
            "track,\n            published_width,\n            published_height,\n            cadence_fps: shared_cadence,",
        );
        let tail = source.split_once(ctor).map(|(_, r)| r).expect("window-share constructor");
        assert!(
            tail[..tail.len().min(2500)].contains(concat!("\n            frames_", "pushed,\n")),
            "the window-share track must store the same Arc the stats loop clones"
        );
    }

    #[test]
    fn encoder_wedge_input_gap_resets_the_streak() {
        // Two wedged samples, a minimized (no input) sample, then one more
        // wedged sample must NOT reach the 3-sample trigger.
        let mut harness = WedgeHarness::new();
        harness.poll_n(2, wedged_sample());
        harness.poll(EncoderOutputSample { frames_pushed: 0, ..wedged_sample() });
        harness.poll(wedged_sample());
        assert!(harness.requested.is_empty());
    }

    #[test]
    fn encoder_wedge_waits_for_the_full_trigger_window_before_acting() {
        // #427 fallback: the field symptom is a 60s+ run of 0fps, so acting on
        // one noisy sample would republish a share that is merely between
        // keyframes. The guard must stay silent until the window is full.
        let mut harness = WedgeHarness::new();
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES - 1, wedged_sample());
        assert!(
            harness.requested.is_empty(),
            "a wedge shorter than the trigger window must not republish"
        );
        harness.poll(wedged_sample());
        assert_eq!(harness.requested, vec![EncoderRecoveryStep::Republish]);
    }

    #[test]
    fn encoder_wedge_escalates_to_the_software_encoder_then_stops() {
        // The issue's remediation order: recreate the encoder, and if
        // VideoToolbox stays unavailable, fall back to software -- once. A
        // permanently dead encoder must NOT turn this into a republish loop.
        let mut harness = WedgeHarness::new();
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES, wedged_sample());
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES, wedged_sample());
        assert_eq!(
            harness.requested,
            vec![
                EncoderRecoveryStep::Republish,
                EncoderRecoveryStep::FallBackToSoftware
            ],
            "recreate first, software only after the recreate did not help"
        );
        // Still zero frames after both steps: nothing further is requested.
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 3, wedged_sample());
        assert_eq!(
            harness.requested.len(),
            ENCODER_WEDGE_MAX_RECOVERY_STEPS as usize,
            "the recovery budget is per share and does not refill"
        );
        assert_eq!(harness.guard.recovery_steps, ENCODER_WEDGE_MAX_RECOVERY_STEPS);
    }

    #[test]
    fn encoder_wedge_never_fires_on_an_unfunded_stream() {
        // An unfunded rung (target 0bps) legitimately encodes nothing; that is
        // allocator policy, not a wedged encoder, and republishing would churn
        // a healthy share.
        let mut harness = WedgeHarness::new();
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 4, unfunded_sample());
        assert!(harness.requested.is_empty());
    }

    #[test]
    fn encoder_wedge_streak_resets_when_the_encoder_produces_a_frame() {
        let mut harness = WedgeHarness::new();
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES - 1, wedged_sample());
        harness.poll(encoding_sample(150));
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES - 1, wedged_sample());
        assert!(
            harness.requested.is_empty(),
            "a single encoded interval clears the streak"
        );
        harness.poll(wedged_sample());
        assert_eq!(harness.requested, vec![EncoderRecoveryStep::Republish]);
    }

    #[test]
    fn encoder_wedge_budget_survives_the_recovery_republish() {
        // A republication created by a recovery inherits the spent budget, so
        // the escalation continues (software) instead of starting over
        // (recreate again).
        let mut harness = WedgeHarness::with_steps_used(1);
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES, wedged_sample());
        assert_eq!(
            harness.requested,
            vec![EncoderRecoveryStep::FallBackToSoftware]
        );
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 2, wedged_sample());
        assert_eq!(harness.requested.len(), 1);
    }

    /// #527: drives `drive_wedge_recovery_step` with fake attempts and returns
    /// the `is_retry` flag of every attempt made plus the final outcome.
    async fn drive_with(
        step: EncoderRecoveryStep,
        outcomes: &[WedgeRecoveryAttempt],
    ) -> (Vec<bool>, WedgeRecoveryAttempt) {
        let calls = std::cell::RefCell::new(Vec::new());
        let result = drive_wedge_recovery_step(step, None, |is_retry| {
            let index = {
                let mut calls = calls.borrow_mut();
                calls.push(is_retry);
                calls.len() - 1
            };
            let outcome = outcomes[index];
            async move { outcome }
        })
        .await;
        (calls.into_inner(), result)
    }

    #[tokio::test(start_paused = true)]
    async fn superseded_then_failed_last_wedge_step_retries_once_and_reports() {
        use crate::logging::{EncoderWedgeDiagnostic, SentryDiagnosticEvent};
        use WedgeRecoveryAttempt::*;
        take_wedge_reports();
        // Superseded with the wedged publication still live, then the retry's
        // publish fails: exactly one retry, then a distinct exhaustion report.
        let (calls, result) =
            drive_with(EncoderRecoveryStep::FallBackToSoftware, &[NotReplaced, NotReplaced]).await;
        assert_eq!(calls, vec![false, true], "one attempt plus exactly one retry");
        assert_eq!(result, NotReplaced);
        assert_eq!(
            take_wedge_reports(),
            vec![SentryDiagnosticEvent::EncoderWedgeExhausted(EncoderWedgeDiagnostic {
                action: EncoderWedgeActionTag::RecoveryRepublishFailed,
            })]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wedge_step_retry_that_replaces_the_track_recovers_quietly() {
        use WedgeRecoveryAttempt::*;
        take_wedge_reports();
        let (calls, result) =
            drive_with(EncoderRecoveryStep::FallBackToSoftware, &[NotReplaced, Replaced]).await;
        assert_eq!(calls, vec![false, true]);
        assert_eq!(result, Replaced);
        assert!(take_wedge_reports().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn wedge_step_that_replaced_or_became_moot_is_not_retried() {
        use WedgeRecoveryAttempt::*;
        take_wedge_reports();
        for first in [Replaced, NoLongerNeeded] {
            let (calls, result) = drive_with(EncoderRecoveryStep::FallBackToSoftware, &[first]).await;
            assert_eq!(calls, vec![false], "{first:?} must not retry");
            assert_eq!(result, first);
        }
        // A retry that finds the wedged publication already replaced (or the
        // share gone) is done, not a failure.
        let (calls, result) =
            drive_with(EncoderRecoveryStep::FallBackToSoftware, &[NotReplaced, NoLongerNeeded])
                .await;
        assert_eq!(calls, vec![false, true]);
        assert_eq!(result, NoLongerNeeded);
        assert!(take_wedge_reports().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn failed_first_wedge_step_retries_but_leaves_exhaustion_to_the_escalation() {
        use WedgeRecoveryAttempt::*;
        take_wedge_reports();
        // Step 1 failing twice still leaves step 2 on the wedged publication's
        // guard, so it is not reported as exhausted.
        let (calls, result) =
            drive_with(EncoderRecoveryStep::Republish, &[NotReplaced, NotReplaced]).await;
        assert_eq!(calls, vec![false, true]);
        assert_eq!(result, NotReplaced);
        assert!(take_wedge_reports().is_empty());
    }

    #[test]
    fn encoder_wedge_without_a_wired_action_still_reports_but_does_not_act() {
        // The camera path and test publishes attach no recovery action: the
        // guard must not claim it asked for one, must not spend budget it
        // cannot use, and must not then report a fake exhaustion (#525: every
        // Windows wedge read "after 2 recovery steps" after zero attempts).
        take_wedge_reports();
        let mut harness = WedgeHarness::new();
        harness.action_wired = false;
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 3, wedged_sample());
        assert_eq!(harness.requested.len(), 1, "asked once, then quiet");
        assert_eq!(harness.guard.recovery_steps, 0, "no step was taken");
        assert_eq!(
            take_wedge_reports(),
            vec![crate::logging::SentryDiagnosticEvent::EncoderWedged(
                crate::logging::EncoderWedgeDiagnostic {
                    action: EncoderWedgeActionTag::NotWired,
                }
            )],
            "exactly one not-wired report and no Exhausted"
        );
    }

    #[test]
    fn encoder_wedge_recovery_chain_uses_the_step_settings_both_sessions_share() {
        // Each step's replacement inherits `steps_used_after` as its starting
        // budget (as the stats loop seeds the guard from the recovery), so the
        // chain is recreate -> software -> exhausted across publications.
        let mut harness = WedgeHarness::new();
        harness.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES, wedged_sample());
        assert_eq!(harness.requested, vec![EncoderRecoveryStep::Republish]);
        let step = harness.requested[0];
        assert!(!step.forces_software_encoder());

        let mut replacement = WedgeHarness::with_steps_used(step.steps_used_after());
        replacement.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES, wedged_sample());
        assert_eq!(replacement.requested, vec![EncoderRecoveryStep::FallBackToSoftware]);
        let step = replacement.requested[0];
        assert!(step.forces_software_encoder());

        take_wedge_reports();
        let mut software = WedgeHarness::with_steps_used(step.steps_used_after());
        software.poll_n(ENCODER_WEDGE_TRIGGER_SAMPLES * 2, wedged_sample());
        assert!(software.requested.is_empty(), "the budget is spent");
        assert_eq!(
            take_wedge_reports(),
            vec![crate::logging::SentryDiagnosticEvent::EncoderWedgeExhausted(
                crate::logging::EncoderWedgeDiagnostic {
                    action: EncoderWedgeActionTag::Exhausted,
                }
            )]
        );
    }

    #[test]
    fn rung_is_starved_below_the_guard_fraction() {
        // Field-observed: 288kbps of a configured 8,000,000bps ceiling
        // (3.6%) -- far below the 25% guard threshold.
        assert!(rung_is_starved(288_000, 8_000_000));
        // A healthy rung running near its ceiling is not starved.
        assert!(!rung_is_starved(7_500_000, 8_000_000));
        // Exactly at the threshold is not (yet) starved -- strictly below.
        assert!(!rung_is_starved(2_000_000, 8_000_000));
        assert!(rung_is_starved(1_999_999, 8_000_000));
        // A zero target means the allocator has no current demand for this
        // layer, not that the layer is congested. Never let that transient
        // no-demand state trigger the sender throttle, even when a lower
        // layer is active.
        assert!(!rung_is_starved(0, 8_000_000));
        // An unconfigured (zero-ceiling) rung is never reported starved --
        // nothing to compare against.
        assert!(!rung_is_starved(0, 0));
    }

    /// A lower rung that IS funded and delivering -- #907's actual field
    /// case (`q` funded at ~2.58Mbps of its 2.8125Mbps ceiling over a
    /// 2.58Mbps link). This is the premise the guard was built on.
    const FUNDED_LOWER: LowerRungActivity = LowerRungActivity {
        funded: true,
        delivering: true,
    };
    /// #107's field case: `rid=q target=0kbps encoded=0x0 fps=0.0` in all
    /// 122 samples of the session.
    const DARK_LOWER: LowerRungActivity = LowerRungActivity {
        funded: false,
        delivering: false,
    };

    #[test]
    fn starvation_guard_throttles_only_after_sustained_starvation() {
        let mut state = RungFundingState::Funded;
        let mut count = 0u32;
        // Two starved samples: not yet enough (trigger is 3).
        for _ in 0..2 {
            let (next_count, _, next_state) =
                rung_starvation_next_state(state, true, true, count, 0);
            count = next_count;
            state = next_state;
        }
        assert_eq!(state, RungFundingState::Funded);
        // A healthy sample in between resets the streak entirely.
        let (reset_count, _, reset_state) =
            rung_starvation_next_state(state, false, true, count, 0);
        assert_eq!(reset_state, RungFundingState::Funded);
        assert_eq!(reset_count, 0);

        // Three consecutive starved samples DO trip it.
        let mut state = RungFundingState::Funded;
        let mut count = 0u32;
        for _ in 0..RUNG_STARVATION_GUARD_TRIGGER_SAMPLES {
            let (next_count, _, next_state) =
                rung_starvation_next_state(state, true, true, count, 0);
            count = next_count;
            state = next_state;
        }
        assert_eq!(state, RungFundingState::Throttled);
    }

    #[test]
    fn starvation_guard_throttled_recognizes_external_recovery_immediately() {
        // #907 review finding 4: if something ELSE (a quality switch) already
        // restored healthy funding, the guard must not wait out the full
        // probe interval before noticing -- the very next sample already
        // proves it.
        let (count, failures, state) =
            rung_starvation_next_state(RungFundingState::Throttled, false, true, 3, 1);
        assert_eq!(state, RungFundingState::Funded);
        assert_eq!(count, 0);
        assert_eq!(failures, 0);
    }

    #[test]
    fn starvation_guard_reprobes_after_the_probe_interval_then_decides() {
        let mut state = RungFundingState::Throttled;
        let mut count = 0u32;
        for _ in 0..RUNG_STARVATION_GUARD_PROBE_BASE_SAMPLES {
            let (next_count, _, next_state) =
                rung_starvation_next_state(state, true, true, count, 0);
            count = next_count;
            state = next_state;
        }
        assert_eq!(
            state,
            RungFundingState::Probing,
            "should enter Probing after the interval"
        );

        // Still starved once probed: back to Throttled, one more failure
        // recorded.
        let (_, failures, still_starved) =
            rung_starvation_next_state(RungFundingState::Probing, true, true, 0, 0);
        assert_eq!(still_starved, RungFundingState::Throttled);
        assert_eq!(failures, 1);

        // Healthy once probed: recovers to Funded immediately, failures reset.
        let (_, failures, recovered) =
            rung_starvation_next_state(RungFundingState::Probing, false, true, 0, 2);
        assert_eq!(recovered, RungFundingState::Funded);
        assert_eq!(failures, 0);
    }

    #[test]
    fn starvation_guard_probe_backoff_grows_then_gives_up() {
        // 30s, 60s, 120s (in samples), matching `transport::subscriber`'s
        // schedule by design.
        assert_eq!(
            rung_starvation_probe_interval_samples(0),
            RUNG_STARVATION_GUARD_PROBE_BASE_SAMPLES
        );
        assert_eq!(
            rung_starvation_probe_interval_samples(1),
            RUNG_STARVATION_GUARD_PROBE_BASE_SAMPLES * 2
        );
        assert_eq!(
            rung_starvation_probe_interval_samples(2),
            RUNG_STARVATION_GUARD_PROBE_MAX_SAMPLES
        );
        assert_eq!(
            rung_starvation_probe_interval_samples(100),
            RUNG_STARVATION_GUARD_PROBE_MAX_SAMPLES
        );

        // #907 review (Gemini, "the sender guard has no failure cap"): after
        // `RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP` failed probes in a row,
        // the guard stops probing on the fast schedule rather than probing
        // every 30s forever. Drives the `Probing` arm directly (independent
        // of the `Throttled` interval wait between attempts, which
        // `starvation_guard_reprobes_after_the_probe_interval_then_decides`
        // already covers) to isolate the escalation itself.
        let mut failures = 0u32;
        let mut last_state = RungFundingState::Probing;
        for _ in 0..RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP {
            let (_, next_failures, next_state) =
                rung_starvation_next_state(RungFundingState::Probing, true, true, 0, failures);
            failures = next_failures;
            last_state = next_state;
        }
        assert_eq!(last_state, RungFundingState::GivenUp);
        assert_eq!(failures, RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP);

        // GivenUp still recognizes an external recovery on the very next
        // sample.
        let (_, reset_failures, recovered) =
            rung_starvation_next_state(RungFundingState::GivenUp, false, true, 0, failures);
        assert_eq!(recovered, RungFundingState::Funded);
        assert_eq!(reset_failures, 0);
    }

    #[test]
    fn given_up_is_not_absorbing_and_reprobes_on_the_slow_cadence() {
        // #107: `GivenUp` used to be terminal -- a real session sat in it at
        // 50kbps for the last six minutes of its publish. "Give up" must
        // mean "probe rarely", never "never probe again".
        let mut state = RungFundingState::GivenUp;
        let mut count = 0u32;
        let failures = RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP;

        // It holds for the full slow interval and does NOT probe early...
        for sample in 1..RUNG_STARVATION_GUARD_GIVEN_UP_PROBE_SAMPLES {
            let (next_count, next_failures, next_state) =
                rung_starvation_next_state(state, true, true, count, failures);
            count = next_count;
            state = next_state;
            assert_eq!(
                state,
                RungFundingState::GivenUp,
                "sample {sample} must still be holding, not probing"
            );
            assert_eq!(next_failures, failures, "the failure count must not drift while holding");
        }
        // ...and then probes of its own initiative.
        let (_, _, probing) = rung_starvation_next_state(state, true, true, count, failures);
        assert_eq!(probing, RungFundingState::Probing);

        // A failed slow probe returns to GivenUp (it does NOT fall back to
        // the fast 30s schedule), so the cost stays bounded at one probe per
        // ~300s no matter how long the publish runs.
        let (_, more_failures, back_to_given_up) =
            rung_starvation_next_state(RungFundingState::Probing, true, true, 0, failures);
        assert_eq!(back_to_given_up, RungFundingState::GivenUp);
        assert!(more_failures > failures, "failures keep accumulating, saturating");

        // A SUCCESSFUL slow probe fully recovers, failures reset to zero.
        let (_, reset, recovered) =
            rung_starvation_next_state(RungFundingState::Probing, false, true, 0, failures);
        assert_eq!(recovered, RungFundingState::Funded);
        assert_eq!(reset, 0);
    }

    #[test]
    fn the_premise_check_overrides_every_state() {
        // #107 step 2: with no rung worth protecting, throttling is pure
        // loss. The machine must refuse to enter `Throttled` AND must leave
        // any throttled state immediately if the lower rung goes dark.
        for state in [
            RungFundingState::Funded,
            RungFundingState::Throttled,
            RungFundingState::Probing,
            RungFundingState::GivenUp,
        ] {
            let (count, failures, next) = rung_starvation_next_state(state, true, false, 2, 3);
            assert_eq!(
                next,
                RungFundingState::Funded,
                "{state:?} must restore the configured ceiling when nothing is worth protecting"
            );
            assert_eq!(count, 0);
            assert_eq!(failures, 0);
        }
    }

    #[test]
    fn lower_rung_activity_reads_funding_and_delivery_from_the_same_poll() {
        let guarded = "h";
        // #107 field case: `q` flat zero on every axis, all session.
        let dark = [
            RungSample { rid: "h".into(), target_bitrate_bps: 681_000.0, frames_per_second: 1.0 },
            RungSample { rid: "q".into(), target_bitrate_bps: 0.0, frames_per_second: 0.0 },
        ];
        assert_eq!(lower_rung_activity(&dark, guarded), DARK_LOWER);
        assert!(!lower_rung_activity(&dark, guarded).worth_protecting());

        // #907 field case: `q` funded and delivering.
        let funded = [
            RungSample { rid: "h".into(), target_bitrate_bps: 288_000.0, frames_per_second: 4.0 },
            RungSample { rid: "q".into(), target_bitrate_bps: 2_580_000.0, frames_per_second: 30.0 },
        ];
        assert!(lower_rung_activity(&funded, guarded).worth_protecting());

        // Funding can briefly precede encoder output during convergence. It is
        // useful diagnostic evidence, but not enough to justify reducing the
        // only rung that is actually delivering.
        let funded_only = [
            RungSample { rid: "h".into(), target_bitrate_bps: 288_000.0, frames_per_second: 0.0 },
            RungSample { rid: "q".into(), target_bitrate_bps: 900_000.0, frames_per_second: 0.0 },
        ];
        assert_eq!(
            lower_rung_activity(&funded_only, guarded),
            LowerRungActivity { funded: true, delivering: false }
        );
        assert!(!lower_rung_activity(&funded_only, guarded).worth_protecting());

        // The guarded rung's own numbers are never mistaken for a lower
        // rung's.
        let only_top = [RungSample {
            rid: "h".into(),
            target_bitrate_bps: 3_000_000.0,
            frames_per_second: 30.0,
        }];
        assert_eq!(lower_rung_activity(&only_top, guarded), DARK_LOWER);
    }

    /// #504: the Windows MF "hardware" H.264 encoder search must never
    /// enumerate synchronous MFTs. With MFT_ENUM_FLAG_SYNCMFT in the mask, a
    /// machine with no hardware encoder got Microsoft's synchronous software
    /// MFT, the async-only encoder failed InitEncode, and every window share
    /// encoded zero frames. Calls the real C++ policy the MF factory uses
    /// (vendor/webrtc-sys/src/mf/mf_enum_flags.h).
    #[test]
    fn mf_hardware_h264_encoder_search_excludes_sync_software_mfts() {
        use webrtc_sys::mf_enum_flags::ffi::{
            MfEnumIncludesSoftwareMfts, MfEnumIncludesSyncMfts, MfH264EncoderEnumFlags,
        };
        // mfapi.h MFT_ENUM_FLAG_* values.
        const SYNCMFT: u32 = 0x1;
        const ASYNCMFT: u32 = 0x2;
        const HARDWARE: u32 = 0x4;
        const SORTANDFILTER: u32 = 0x40;

        // ASYNCMFT adds asynchronous *software* MFTs; hardware MFTs are
        // asynchronous by contract and covered by HARDWARE alone.
        let hardware_only = MfH264EncoderEnumFlags(true);
        assert_eq!(hardware_only, HARDWARE | SORTANDFILTER);
        assert!(!MfEnumIncludesSyncMfts(hardware_only));
        assert!(!MfEnumIncludesSoftwareMfts(hardware_only));
        // The 0.9.35 mask must read as including sync MFTs, or the assertions
        // above could pass for a detector that never fires.
        assert!(MfEnumIncludesSyncMfts(SYNCMFT | ASYNCMFT | HARDWARE));
        assert!(MfEnumIncludesSoftwareMfts(ASYNCMFT | HARDWARE));
        // MFTEnumEx treats a mask with no kind bits as SYNCMFT.
        assert!(MfEnumIncludesSyncMfts(SORTANDFILTER));
        // The non-hardware search still admits software MFTs.
        assert!(MfEnumIncludesSyncMfts(MfH264EncoderEnumFlags(false)));
    }

    /// #410: the macOS encoder is built with a level token that removes
    /// RTCVideoEncoderH264's level-derived frame-rate clamp at every size
    /// Petal encodes, while the negotiated Level 3.1 (what the SFU answers)
    /// clamps exactly as the field logs showed. Calls the real C++ the ObjC
    /// encoder factory runs (vendor/webrtc-sys/src/h264_encoder_level.cpp).
    #[test]
    fn h264_encoder_level_fits_every_published_resolution() {
        use webrtc_sys::h264_encoder_level::ffi::{
            EncoderH264ProfileLevelId, H264EncoderMaxFrameRate,
        };
        const NEGOTIATED: &str = "42e01f"; // Constrained Baseline, Level 3.1

        // The negotiated level's clamp, per resolution -- each value matches a
        // logged "maximal allowed frame rate N" line (#410).
        for (width, height, logged_cap) in [
            (1920, 1080, 13), // 1080p camera
            (2560, 1820, 5),  // demand-capped Retina share
            (3200, 2276, 3),  // full Retina share
            (3024, 1964, 4),
        ] {
            assert_eq!(
                H264EncoderMaxFrameRate(NEGOTIATED, width, height),
                logged_cap,
                "{width}x{height}"
            );
        }
        // Level 3.1 only covers 30 fps up to ~1280x720-class frames.
        assert!(H264EncoderMaxFrameRate(NEGOTIATED, 1280, 720) >= 30);

        // Encoder-side id: same profile, AutoLevel token, for every profile
        // the SFU/HighFirst preference can negotiate.
        for (negotiated, fitted) in [
            ("42e01f", "42e016"), // Constrained Baseline 3.1 -> 2.2
            ("42001f", "420016"), // Baseline 3.1
            ("4d001f", "4d0016"), // Main 3.1
            ("640c1f", "640c16"), // Constrained High 3.1
            ("64001f", "640016"), // High 3.1
            ("640034", "640016"), // a higher negotiated level is fitted too
        ] {
            assert_eq!(EncoderH264ProfileLevelId(negotiated), fitted, "{negotiated}");
        }
        // Not an H.264 profile-level-id: passed through untouched.
        assert_eq!(EncoderH264ProfileLevelId("zz"), "zz");
        assert_eq!(EncoderH264ProfileLevelId(""), "");

        // No clamp (0 = VideoToolbox decides) at any size up to the
        // VideoToolbox long-edge cap, so 30 fps sources are encoded at 30 fps.
        let fitted = EncoderH264ProfileLevelId(NEGOTIATED);
        for (width, height) in [
            (640, 360),
            (1280, 720),
            (1920, 1080),
            (2560, 1820),
            (3200, 2276),
            (3024, 2582),
            (VIDEO_TOOLBOX_H264_MAX_LONG_EDGE, 2304),
        ] {
            assert_eq!(
                H264EncoderMaxFrameRate(&fitted, width, height),
                0,
                "{width}x{height}"
            );
        }
    }

    /// PETAL-DESKTOP-4Y: the publish floor comes from the ladder in use, never
    /// below the adapter's own denominator floor.
    #[test]
    fn min_publishable_edge_is_derived_from_the_simulcast_ladder() {
        for (ladder, expected) in [
            (FullShareSimulcastLadder::Legacy, 16),
            (FullShareSimulcastLadder::LegacyBottom30, 16),
            (FullShareSimulcastLadder::Raised, 8),
            (FullShareSimulcastLadder::TwoRung, 4),
            (FullShareSimulcastLadder::ReducedQ, 4),
            (FullShareSimulcastLadder::HighOnly, ADAPTER_MIN_EDGE),
        ] {
            assert_eq!(min_publishable_edge(ladder), expected, "{ladder:?}");
        }
    }

    #[test]
    fn frames_below_the_publish_floor_are_skipped_on_either_axis() {
        let edge = min_publishable_edge(FullShareSimulcastLadder::TwoRung);
        assert!(frame_below_publishable_edge(0, 600, edge));
        assert!(frame_below_publishable_edge(1200, 2, edge), "thin window");
        assert!(frame_below_publishable_edge(edge - 1, 600, edge));
        assert!(!frame_below_publishable_edge(edge, edge, edge));
        assert!(!frame_below_publishable_edge(1920, 1080, edge));
    }

    /// The only entry into `NativeVideoSource::capture_frame` must run the
    /// floor first (`PublishedTrack` cannot be built offline), and must not
    /// unpublish or hide anything when it skips.
    #[test]
    fn capture_to_source_checks_the_publish_floor_before_capture_frame() {
        let src = include_str!("publisher.rs");
        let start = src.find(concat!("    fn capture_to_source", "<")).expect("capture_to_source");
        let body = &src[start..];
        let guard = body.find("frame_below_publishable_edge(").expect("floor check");
        let push = body
            .find(concat!("capture_frame_counting_source_drops(", "&self.rtc_source"))
            .expect("capture_frame");
        assert!(guard < push, "the floor check must precede capture_frame");
        let skip = &body[guard..push];
        assert!(
            skip.contains(concat!("return Err(PushMiss::", "SkippedDegenerate);")),
            "a skipped frame never reached the source"
        );
        assert!(skip.contains("self.min_publish_edge"), "floor is cached at construction");
        assert!(!skip.contains(concat!("min_publishable_edge", "(")), "no per-frame ladder walk");
        assert!(!skip.contains("unpublish") && !skip.contains("hide"), "{skip}");
        // #534: a drop inside the source is the same outcome, never published.
        let end = body.find("fn note_degenerate_frame_skipped").expect("end");
        let after = &body[push..end];
        assert!(
            after.contains(concat!("self.note_degenerate_frame_skipped(frame_width, frame_height, ", "axis);"))
                && after.contains(concat!("PushMiss::", "SkippedDegenerate")),
            "a source drop must fire the diagnostic and count as skipped: {after}"
        );
        assert!(!after.contains("Ok(true)"), "{after}");
    }

    /// #534: the counter delta is only attributable to one frame while the
    /// source has exactly one writer. Every publish source is pushed only via
    /// `capture_frame_counting_source_drops`, from `capture_to_source` (which
    /// holds the spacer lock), and nothing reaches the source via the SDK's
    /// `LocalVideoTrack::rtc_source()`.
    #[test]
    fn the_source_drop_counter_has_a_single_serialized_writer() {
        // Test literals here are concat!-split, so whole-file counts are production.
        let production = include_str!("publisher.rs");
        let push = concat!("capture_frame_counting_source_", "drops(&self.rtc_source");
        assert_eq!(production.matches(push).count(), 1, "one push site");
        assert_eq!(production.matches(concat!(".capture_", "frame(")).count(), 1, "only the helper");
        let start = production.find(concat!("    fn capture_to_source", "<")).expect("fn");
        let body = &production[start..];
        let lock = body.find(concat!("self.source_push_spacer", ".lock_unpoisoned()")).expect("spacer");
        assert!(lock < body.find(push).expect("push"), "the push must hold the spacer lock");
        // No module reaches a published video source through the SDK's
        // `rtc_source()` (audio.rs's is `PlatformAudio`'s audio source).
        let mut stack = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut scanned = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read src") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    scanned += 1;
                    let text = std::fs::read_to_string(&path).expect("read");
                    let hits = text.matches(concat!(".rtc_", "source()")).count();
                    let allowed = usize::from(path.ends_with("transport/audio.rs"));
                    assert_eq!(hits, allowed, "{}", path.display());
                }
            }
        }
        assert!(scanned > 50, "scanned only {scanned} files");
    }

    /// PETAL-DESKTOP-4Y: libwebrtc aborts the whole process when
    /// `CropAndScale` is asked for a zero-sized buffer (`I420Buffer::Create`
    /// RTC_CHECK). The runtime proof is `transport::tiny_frame_runtime`
    /// (#535); this pin also covers `CropAndScale` sites it cannot reach: the
    /// guard must test all four sizes, and run BEFORE every call.
    #[test]
    fn vendored_on_captured_frame_drops_non_positive_sizes_before_crop_and_scale() {
        let src = vendored_video_track_cpp();
        let guard_text = "adapted_width <= 0 || adapted_height <= 0 || crop_width <= 0 ||";
        let mut calls = 0;
        for (crop, _) in src.match_indices("->CropAndScale(") {
            calls += 1;
            let guard = src[..crop].rfind(guard_text).expect("guard before every CropAndScale");
            let between = &src[guard..crop];
            assert!(between.contains("crop_height <= 0"), "{between}");
            assert!(between.contains("return false;"), "the guard must drop the frame");
            assert!(
                !between.contains("CropAndScale("),
                "each CropAndScale needs its own guard: {between}"
            );
            assert!(
                !between.contains("\nbool ") && !between.contains("\nvoid "),
                "the guard must be in the same function as the call: {between}"
            );
        }
        assert!(calls >= 1, "no CropAndScale call found; the pin is stale");
    }

    /// Native WebRTC lines become Sentry breadcrumbs and the scrubber leaves
    /// sizes alone, so the drop warning must not stream any dimension.
    #[test]
    fn vendored_degenerate_frame_warning_logs_no_raw_sizes() {
        let src = vendored_video_track_cpp();
        let guard = src
            .find("adapted_width <= 0 || adapted_height <= 0 || crop_width <= 0 ||")
            .expect("guard");
        let end = guard + src[guard..].find("return false;").expect("guard return");
        let block = &src[guard..end];
        let log = block.find("RTC_LOG(").expect("the drop is still logged");
        let stmt = &block[log..log + block[log..].find(';').expect("log statement end")];
        for streamed in stmt.split("<<").skip(1) {
            let streamed = streamed.trim();
            assert!(
                streamed.starts_with('"') || streamed == "which",
                "only literals or the closed reason may be logged, got `{streamed}`"
            );
        }
        assert!(block.contains("? \"adapted\" : \"crop\""), "closed reason: {block}");
    }

    /// The floor rests on `AdaptedVideoTrackSource(4)`: a bump that changes it
    /// must re-derive `ADAPTER_MIN_EDGE`.
    #[test]
    fn adapter_min_edge_matches_the_vendored_source_alignment() {
        let src = vendored_video_track_cpp();
        let at = src.find("webrtc::AdaptedVideoTrackSource(").expect("source ctor");
        let digits: String = src[at + "webrtc::AdaptedVideoTrackSource(".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        assert_eq!(digits.parse::<u32>().expect("alignment literal"), ADAPTER_MIN_EDGE);
    }

    fn vendored_video_track_cpp() -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../vendor/webrtc-sys/src/video_track.cpp");
        std::fs::read_to_string(&path).expect("read vendored video_track.cpp")
    }

    /// WARN records become Sentry breadcrumbs and the scrubber leaves sizes
    /// and track names alone, so the skip warning must carry neither.
    #[test]
    fn degenerate_skip_warning_carries_no_raw_size_or_track_name() {
        use crate::logging::{DegenerateAxisTag, DegenerateFrameDiagnostic};
        let diagnostic = DegenerateFrameDiagnostic {
            frame_geometry: camera_geometry_bucket(2, 600),
            published_geometry: camera_geometry_bucket(1280, 720),
            axis: degenerate_axis(2, 600, 4),
        };
        assert_eq!(diagnostic.axis, DegenerateAxisTag::Width);
        let camera = degenerate_skip_warning("petal-camera-alice@example.com", diagnostic);
        let redacted = crate::logging::redact_for_export(&camera);
        for line in [&camera, &redacted] {
            assert!(!line.contains("alice"), "{line}");
            assert!(!line.chars().any(|c| c.is_ascii_digit()), "raw size in {line}");
        }
        assert!(camera.contains("camera") && camera.contains("axis width"), "{camera}");
        let window = degenerate_skip_warning("petal-window-1234", diagnostic);
        assert!(!window.contains("1234") && window.contains("window"), "{window}");
        assert_eq!(
            window,
            "publisher: skipping degenerate window frame (frame tiny, published medium, axis width); holding the last frame"
        );
        // The only warn! in the skip path is this closed line.
        let src = include_str!("publisher.rs");
        let start = src.find(concat!("    fn note_degenerate_frame", "_skipped(")).expect("fn");
        let body = &src[start..start + src[start..].find("\n    }\n").expect("end")];
        assert_eq!(body.matches("log::warn!(").count(), 1, "{body}");
        assert!(body.contains(concat!("log::warn!(\"{}\", degenerate_skip_", "warning(")), "{body}");
        assert!(!body.contains("log::info!("), "INFO is a breadcrumb too: {body}");
    }

    #[test]
    fn degenerate_axis_names_the_edge_under_the_floor() {
        use crate::logging::DegenerateAxisTag::*;
        assert_eq!(degenerate_axis(2, 600, 4), Width);
        assert_eq!(degenerate_axis(1200, 2, 4), Height);
        assert_eq!(degenerate_axis(2, 2, 4), Both);
        assert_eq!(degenerate_axis(4, 4, 4), NotApplicable);
    }

    /// A skip is `None` ("never reached the source"), not `Some(false)` (a
    /// limiter rejection the pump retries): `PublishedTrack` cannot be built
    /// offline, so pin the real chokepoint and its callers.
    #[test]
    fn a_skipped_frame_is_none_and_every_caller_propagates_it() {
        let src = include_str!("publisher.rs");
        let start = src.find(concat!("    fn capture_to_source", "<")).expect("capture_to_source");
        let end = start + src[start..].find("fn note_degenerate_frame_skipped").expect("end");
        let body = &src[start..end];
        assert!(body.contains("-> Result<bool, PushMiss>"), "{body}");
        assert!(
            body.contains(concat!("return Err(PushMiss::", "SkippedDegenerate);")),
            "a skip must be SkippedDegenerate: {body}"
        );
        let callers = src.matches(concat!("self.capture_to_source(", "&frame")).count();
        let propagated = src.matches(concat!("&mut capture_frame_started)", "?;")).count();
        assert_eq!(callers, 3, "capture_to_source callers changed; re-audit the skip outcome");
        assert_eq!(propagated, 2, "the two copied-frame callers must `?` the skip");
        assert!(
            src.contains(concat!("Ok(None) => return Err(PushMiss::", "SkippedDegenerate),")),
            "zero-copy skip must propagate as SkippedDegenerate"
        );
        assert!(!src.contains(concat!("result.unwrap_or", "(false)")));
    }

    /// #500: no macOS H.264 encoder session is created with VideoToolbox
    /// low-latency rate control. In that mode a keyframe at a low bitrate
    /// followed by a bitrate ramp makes VideoToolbox drop most of the next ~8
    /// frames, so a sparse (idle-window) share loses remote-control input
    /// frames. Starts the prebuilt RTCVideoEncoderH264 for real and reads the
    /// VTCompressionSessionCreate override's counters
    /// (vendor/webrtc-sys/src/vt_h264_encoder_spec.mm, PETAL_PATCH.md Patch 7).
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_h264_encoder_sessions_never_enable_low_latency_rate_control() {
        use webrtc_sys::vt_h264_encoder_spec::ffi::{
            VtH264SessionCountersSnapshot, VtH264StartEncoderProbe,
        };
        // Observed on this thread only, so parallel tests cannot interfere.
        // The start itself may fail where no encoder exists (some VMs); the
        // session creation is attempted, and checked, either way.
        let probe = VtH264StartEncoderProbe(960, 600);
        // The encoder's session went through the override...
        assert!(probe.sessions >= 1, "{probe:?}");
        // ...the prebuilt encoder still asks for low-latency rate control (if
        // it stops, this patch is obsolete -- see PETAL_PATCH.md)...
        assert!(probe.low_latency_requested, "{probe:?}");
        // ...and VideoToolbox never received it, here or anywhere in-process.
        assert!(!probe.low_latency_forwarded, "{probe:?}");
        assert_eq!(VtH264SessionCountersSnapshot().low_latency_forwarded, 0);
    }

    /// #408: the verdict receivers get is the guard's own lower-rung summary
    /// from the same poll; a poll with no lower rung reports nothing
    /// (unknown), never "not delivering".
    #[test]
    fn lower_rungs_report_mirrors_the_guard_summary_and_omits_missing_rungs() {
        use crate::pipeline_stats::LowerRungsReport;
        let guarded = "h";
        let dark = [
            RungSample { rid: "h".into(), target_bitrate_bps: 566_000.0, frames_per_second: 0.0 },
            RungSample { rid: "q".into(), target_bitrate_bps: 0.0, frames_per_second: 0.0 },
        ];
        assert_eq!(
            lower_rungs_report(&dark, guarded),
            Some(LowerRungsReport { funded: false, delivering: false })
        );
        let live = [
            RungSample { rid: "h".into(), target_bitrate_bps: 300_000.0, frames_per_second: 2.0 },
            RungSample { rid: "q".into(), target_bitrate_bps: 2_000_000.0, frames_per_second: 30.0 },
        ];
        assert_eq!(
            lower_rungs_report(&live, guarded),
            Some(LowerRungsReport { funded: true, delivering: true })
        );
        let only_top = [RungSample {
            rid: "h".into(),
            target_bitrate_bps: 3_000_000.0,
            frames_per_second: 30.0,
        }];
        assert_eq!(lower_rungs_report(&only_top, guarded), None);
        assert_eq!(lower_rungs_report(&[], guarded), None);
    }

    #[test]
    fn starvation_guard_never_protects_a_single_layer_track() {
        // A non-simulcast (single-layer) publish has no lower rung to free
        // capacity for by throttling its only layer.
        assert!(RungStarvationGuard::for_rid("f", 1).is_none());
    }

    #[test]
    fn starvation_guard_guards_the_ladders_top_rid_explicitly() {
        // #907 review finding 6: NOT "whichever configured layer has the
        // largest bitrate" -- at 4K Reduced quality `q`'s halved ceiling
        // (3,000,000) exceeds `h`'s (2,985,984), which a largest-bitrate
        // heuristic would have picked instead of the real top rung.
        let guard = RungStarvationGuard::for_rid(FullShareSimulcastLadder::TwoRung.top_rid(), 2)
            .expect("two layers must be guarded");
        assert_eq!(guard.rid, "h");
        assert_eq!(guard.state, RungFundingState::Funded);
    }

    #[test]
    fn starvation_guard_observe_reports_a_transition_only_once() {
        let mut guard = RungStarvationGuard::for_rid("h", 2).expect("two layers must be guarded");
        let configured_bitrate_bps = 8_000_000u64;
        let starved = |fps: f64| RungSample {
            rid: "h".into(),
            target_bitrate_bps: 288_000.0,
            frames_per_second: fps,
        };
        assert_eq!(
            guard.observe(&starved(30.0), FUNDED_LOWER, configured_bitrate_bps).state_change,
            None,
            "sample 1: not yet sustained"
        );
        assert_eq!(
            guard.observe(&starved(30.0), FUNDED_LOWER, configured_bitrate_bps).state_change,
            None,
            "sample 2: not yet sustained"
        );
        assert_eq!(
            guard.observe(&starved(30.0), FUNDED_LOWER, configured_bitrate_bps).state_change,
            Some(RungFundingState::Throttled),
            "sample 3: sustained -- transitions and reports it"
        );
        assert_eq!(
            RungStarvationGuard::live_parameters_for(
                RungFundingState::Throttled,
                configured_bitrate_bps,
                30.0
            ),
            (RUNG_STARVATION_GUARD_THROTTLED_BITRATE_BPS, 30.0)
        );
        // No further transition until the probe interval elapses.
        let throttled = RungSample {
            rid: "h".into(),
            target_bitrate_bps: 50_000.0,
            frames_per_second: 30.0,
        };
        assert_eq!(
            guard.observe(&throttled, FUNDED_LOWER, configured_bitrate_bps).state_change,
            None
        );
    }

    #[test]
    fn delivery_degradation_is_reported_once_per_episode_and_distinguishes_funded_from_unfunded() {
        // #107 step 3: the guard used to read `target_bitrate` (FUNDING) and
        // never `frames_per_second` (DELIVERY), so a rung funded at 42kbps
        // and delivering 0fps was indistinguishable from a healthy one.
        let mut guard = RungStarvationGuard::for_rid("h", 2).expect("two layers must be guarded");
        let configured = 3_000_000u64;
        // Funded well above the 25% fraction, but delivering nothing.
        let funded_but_dead = RungSample {
            rid: "h".into(),
            target_bitrate_bps: 2_400_000.0,
            frames_per_second: 0.0,
        };
        assert_eq!(
            guard.observe(&funded_but_dead, FUNDED_LOWER, configured).delivery_change,
            None
        );
        assert_eq!(
            guard.observe(&funded_but_dead, FUNDED_LOWER, configured).delivery_change,
            None
        );
        assert_eq!(
            guard.observe(&funded_but_dead, FUNDED_LOWER, configured).delivery_change,
            Some(RungDelivery::DegradedFunded),
            "3 sustained samples: reported, and reported as FUNDED-but-not-delivering"
        );
        assert_eq!(
            guard.observe(&funded_but_dead, FUNDED_LOWER, configured).delivery_change,
            None,
            "an episode is reported once, never per sample (#905)"
        );
        // Recovery is reported exactly once too.
        let healthy = RungSample {
            rid: "h".into(),
            target_bitrate_bps: 2_400_000.0,
            frames_per_second: 29.0,
        };
        assert_eq!(
            guard.observe(&healthy, FUNDED_LOWER, configured).delivery_change,
            Some(RungDelivery::Healthy)
        );
        assert_eq!(guard.observe(&healthy, FUNDED_LOWER, configured).delivery_change, None);

        // The unfunded flavour is a DIFFERENT condition with its own report.
        let starved_and_dead = RungSample {
            rid: "h".into(),
            target_bitrate_bps: 42_000.0,
            frames_per_second: 0.0,
        };
        let mut last = None;
        for _ in 0..RUNG_STARVATION_GUARD_TRIGGER_SAMPLES {
            last = guard
                .observe(&starved_and_dead, FUNDED_LOWER, configured)
                .delivery_change;
        }
        assert_eq!(last, Some(RungDelivery::DegradedUnfunded));
    }

    // ---- #107: the real observation -> decision -> apply chain ------------

    /// Drives `apply_rung_starvation_guard_sample` -- the SAME function
    /// production calls -- with a scripted stats poll, recording every
    /// `set_publishing_layer_parameters` the guard would issue. Only the
    /// libwebrtc poll and the SDK setter are substituted; the premise check,
    /// the state machine, the ceiling arithmetic and the ordering between
    /// them are all the production ones.
    struct GuardHarness {
        guard: RungStarvationGuard,
        configured: (String, u64, f64),
        applied: Vec<(String, u64, f64)>,
    }

    impl GuardHarness {
        fn new(configured_bitrate_bps: u64) -> Self {
            Self {
                guard: RungStarvationGuard::for_rid("h", 2).expect("two layers must be guarded"),
                configured: ("h".to_string(), configured_bitrate_bps, 30.0),
                applied: Vec::new(),
            }
        }

        /// One 5s poll: the guarded top rung plus one lower rung.
        fn poll(&mut self, top: (f64, f64), lower: (f64, f64)) {
            let samples = vec![
                RungSample {
                    rid: "h".to_string(),
                    target_bitrate_bps: top.0,
                    frames_per_second: top.1,
                },
                RungSample {
                    rid: "q".to_string(),
                    target_bitrate_bps: lower.0,
                    frames_per_second: lower.1,
                },
            ];
            let applied = &mut self.applied;
            let mut apply = |rid: &str, max_bitrate: u64, max_framerate: f64| {
                applied.push((rid.to_string(), max_bitrate, max_framerate));
                "Ok(())".to_string()
            };
            apply_rung_starvation_guard_sample(
                &mut self.guard,
                &samples,
                Some(&self.configured),
                &mut apply,
            );
        }

        fn poll_n(&mut self, n: u32, top: (f64, f64), lower: (f64, f64)) {
            for _ in 0..n {
                self.poll(top, lower);
            }
        }

        fn ceilings(&self) -> Vec<u64> {
            self.applied.iter().map(|(_, bitrate, _)| *bitrate).collect()
        }
    }

    #[test]
    fn guard_chain_still_throttles_the_original_907_case_with_a_funded_lower_rung() {
        // #907's field case: 1080p TwoRung, the lower rung funded at
        // ~2.58Mbps of its own 2.8125Mbps ceiling over a 2.58Mbps link, the
        // top rung starved to 288kbps of 3Mbps. This is the case the guard
        // exists for and it must NOT regress.
        let mut harness = GuardHarness::new(3_000_000);
        harness.poll_n(
            RUNG_STARVATION_GUARD_TRIGGER_SAMPLES,
            (288_000.0, 4.0),
            (2_580_000.0, 30.0),
        );
        assert_eq!(harness.guard.state, RungFundingState::Throttled);
        assert_eq!(
            harness.ceilings(),
            vec![RUNG_STARVATION_GUARD_THROTTLED_BITRATE_BPS],
            "exactly one throttle write, at the 50kbps floor"
        );
    }

    #[test]
    fn guard_chain_does_not_throttle_a_zero_target_top() {
        // A zero target on the top means there is no current demand for that
        // layer. It is not sender evidence that freeing its bandwidth would
        // help, even when a lower rung is delivering.
        let mut harness = GuardHarness::new(3_000_000);
        let zero_top = (0.0, 0.0);
        let delivering_lower = (900_000.0, 30.0);
        harness.poll(zero_top, delivering_lower);
        assert_eq!(harness.guard.state, RungFundingState::Funded);
        assert!(
            harness.applied.is_empty(),
            "one zero target sample must not immediately throttle the top rung"
        );

        let funded_silent_lower = (900_000.0, 0.0);
        harness.poll_n(
            RUNG_STARVATION_GUARD_TRIGGER_SAMPLES * 2,
            zero_top,
            funded_silent_lower,
        );
        assert_eq!(harness.guard.state, RungFundingState::Funded);
        assert!(
            harness.applied.is_empty(),
            "a transient zero target must not pin the top rung at 50kbps"
        );

        // Even while the lower rung is producing frames, a zero target still
        // means the top has no current demand. It is not congestion evidence
        // and must never pin the top ceiling before a capable receiver asks
        // for it.
        harness.poll_n(
            RUNG_STARVATION_GUARD_TRIGGER_SAMPLES * 2,
            zero_top,
            delivering_lower,
        );
        assert_eq!(harness.guard.state, RungFundingState::Funded);
        assert!(
            harness.applied.is_empty(),
            "zero-demand samples must never pin the top rung at 50kbps"
        );
        assert_eq!(
            harness.guard.reported_delivery,
            RungDelivery::DegradedUnfunded,
            "zero target must not be reported as funded"
        );
    }

    #[test]
    fn guard_chain_refuses_to_throttle_when_no_lower_rung_is_funded_or_demanded() {
        // #107's field trajectory, replayed: `rid=h` starved at 681kbps of a
        // configured 3000kbps ceiling, `rid=q` at `target=0kbps
        // encoded=0x0 fps=0.0` in every sample, receiver demand naming only
        // the 2560-wide top rung. Pre-fix this throttled at 15:02:54 and
        // never recovered.
        let mut harness = GuardHarness::new(3_000_000);
        harness.poll_n(20, (681_000.0, 1.0), (0.0, 0.0));
        assert_eq!(
            harness.guard.state,
            RungFundingState::Funded,
            "with nothing to protect the guard must leave the only demanded rung alone"
        );
        assert!(
            harness.applied.is_empty(),
            "no ceiling write at all: {:?}",
            harness.applied
        );
        // ...but the degradation is NOT silent.
        assert!(harness.guard.consecutive_low_fps_samples >= RUNG_STARVATION_GUARD_TRIGGER_SAMPLES);
        assert_eq!(harness.guard.reported_delivery, RungDelivery::DegradedUnfunded);
        assert!(harness.guard.reported_premise_refusal);
    }

    #[test]
    fn guard_chain_recovers_from_given_up_when_funding_returns() {
        // Full #107 trajectory with a funded lower rung: throttle, three
        // failed probes, give up -- then prove the publish is NOT stuck
        // there. Both recovery routes are exercised: the slow self-initiated
        // re-probe, and an externally-restored allocation.
        let mut harness = GuardHarness::new(3_000_000);
        let starved_top = (681_000.0, 1.0);
        let funded_lower = (2_580_000.0, 30.0);

        harness.poll_n(RUNG_STARVATION_GUARD_TRIGGER_SAMPLES, starved_top, funded_lower);
        assert_eq!(harness.guard.state, RungFundingState::Throttled);

        // Three failed probes on the 30s/60s/120s schedule.
        for failures in 0..RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP {
            let interval = rung_starvation_probe_interval_samples(failures);
            harness.poll_n(interval, starved_top, funded_lower); // -> Probing
            harness.poll(starved_top, funded_lower); // probe fails
        }
        assert_eq!(harness.guard.state, RungFundingState::GivenUp);
        assert_eq!(
            *harness.ceilings().last().expect("a ceiling write"),
            RUNG_STARVATION_GUARD_THROTTLED_BITRATE_BPS
        );

        // Pre-#107 this is where the publish ended: pinned at 50kbps for
        // good. Now it holds for the slow interval and then probes itself.
        let writes_before = harness.applied.len();
        harness.poll_n(
            RUNG_STARVATION_GUARD_GIVEN_UP_PROBE_SAMPLES - 1,
            starved_top,
            funded_lower,
        );
        assert_eq!(
            harness.applied.len(),
            writes_before,
            "the slow cadence must not probe early"
        );
        harness.poll(starved_top, funded_lower);
        assert_eq!(harness.guard.state, RungFundingState::Probing);
        assert_eq!(
            *harness.ceilings().last().expect("a ceiling write"),
            3_000_000,
            "a probe restores the full configured ceiling"
        );

        // Funding has recovered by the time the probe lands.
        harness.poll((2_600_000.0, 29.0), funded_lower);
        assert_eq!(harness.guard.state, RungFundingState::Funded);
        assert_eq!(harness.guard.consecutive_probe_failures, 0);
        assert_eq!(
            *harness.ceilings().last().expect("a ceiling write"),
            3_000_000,
            "the configured ceiling is restored without a republish or focus switch"
        );
    }

    #[test]
    fn guard_chain_recovers_from_given_up_when_the_lower_rung_goes_dark() {
        // The other condition change #107 names: the subscriber that made
        // the lower rung worth protecting leaves. The premise stops holding,
        // so the ceiling must come back immediately -- no probe interval.
        let mut harness = GuardHarness::new(3_000_000);
        let starved_top = (681_000.0, 1.0);
        let funded_lower = (2_580_000.0, 30.0);
        harness.poll_n(RUNG_STARVATION_GUARD_TRIGGER_SAMPLES, starved_top, funded_lower);
        for failures in 0..RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP {
            harness.poll_n(
                rung_starvation_probe_interval_samples(failures),
                starved_top,
                funded_lower,
            );
            harness.poll(starved_top, funded_lower);
        }
        assert_eq!(harness.guard.state, RungFundingState::GivenUp);

        harness.poll(starved_top, (0.0, 0.0));
        assert_eq!(harness.guard.state, RungFundingState::Funded);
        assert_eq!(
            *harness.ceilings().last().expect("a ceiling write"),
            3_000_000
        );
    }

    #[test]
    fn guard_chain_ignores_a_poll_that_never_mentions_the_guarded_rid() {
        // Defensive: a stats poll that only carries the lower rung must not
        // be read as "the top rung is starved at 0kbps".
        let mut harness = GuardHarness::new(3_000_000);
        let samples = vec![RungSample {
            rid: "q".to_string(),
            target_bitrate_bps: 0.0,
            frames_per_second: 0.0,
        }];
        for _ in 0..10 {
            let applied = &mut harness.applied;
            let mut apply = |rid: &str, max_bitrate: u64, max_framerate: f64| {
                applied.push((rid.to_string(), max_bitrate, max_framerate));
                "Ok(())".to_string()
            };
            apply_rung_starvation_guard_sample(
                &mut harness.guard,
                &samples,
                Some(&harness.configured),
                &mut apply,
            );
        }
        assert_eq!(harness.guard.state, RungFundingState::Funded);
        assert!(harness.applied.is_empty());
    }

    #[test]
    fn current_top_rid_parameters_matches_layer_parameters_for_the_top_rid() {
        // This is the exact computation `PublishedTrack::set_quality` uses;
        // the guard must always agree with it (#907 review finding 4).
        let (rid, max_bitrate, max_framerate) = current_top_rid_parameters(
            ShareQuality::Full,
            1920,
            1080,
            FullShareSimulcastLadder::TwoRung,
        )
        .expect("TwoRung's top rid must be present");
        assert_eq!(rid, "h");
        assert_eq!(max_bitrate, EXPECTED_TWO_RUNG_TOP_BPS);
        assert_eq!(max_framerate, 30.0);

        // Reduced quality must also be reflected, exercising the same path
        // the guard's `Arc<Mutex<ShareQuality>>` fresh-read would take after
        // a live Full -> Reduced switch.
        let (_, reduced_bitrate, reduced_framerate) = current_top_rid_parameters(
            ShareQuality::Reduced,
            1920,
            1080,
            FullShareSimulcastLadder::TwoRung,
        )
        .expect("TwoRung's top rid must be present for Reduced too");
        assert_eq!(reduced_bitrate, 2_000_000);
        assert_eq!(reduced_framerate, 4.0);
    }

    #[test]
    fn camera_source_is_published_as_realtime_video_not_screen_content() {
        // #313: a screencast camera could not step down while a share held the
        // uplink and froze into a keyframe-per-PLI loop on Windows.
        assert!(!CAMERA_SOURCE_IS_SCREENCAST);
        assert_eq!(video_content_type_label(CAMERA_SOURCE_IS_SCREENCAST), "realtime-video");
        assert_eq!(video_content_type_label(true), "screen");
    }

    #[test]
    fn camera_holds_its_resolution_on_macos_and_may_step_down_on_windows() {
        // #456: a realtime camera on macOS was resized by the initial frame
        // dropper and quality scaler, re-creating the VideoToolbox encoder on
        // every step. #313: Windows must still be able to step down.
        let options = camera_publish_options(1280, 720, 30.0);
        if cfg!(target_os = "macos") {
            assert_eq!(
                options.degradation_preference,
                Some(DegradationPreference::MaintainResolution)
            );
        } else {
            assert_eq!(options.degradation_preference, None);
        }
        // The content type stays realtime video either way.
        assert!(!CAMERA_SOURCE_IS_SCREENCAST);
        // Screen shares are configured by the SDK's screenshare branch, not here.
        assert_eq!(full_share_publish_options(1920, 1080).degradation_preference, None);
    }

    #[test]
    fn camera_publish_options_pin_single_source_encoding() {
        let options = camera_publish_options(1280, 720, 30.0);

        assert_eq!(options.source, TrackSource::Camera);
        assert_eq!(options.video_codec, VideoCodec::H264);
        assert_eq!(options.video_encoder, select_encoder_backend(false));
        assert!(options.frame_metadata_features.user_timestamp);
        assert!(options.frame_metadata_features.frame_id);
        assert!(!options.simulcast);
        assert!(options.simulcast_layers.is_none());

        let source_encoding = options
            .video_encoding
            .as_ref()
            .expect("camera publish must keep an explicit source ceiling");
        assert_eq!(source_encoding.max_bitrate, CAMERA_MAX_BITRATE_BPS);
        assert_eq!(source_encoding.max_framerate, CAMERA_MAX_FRAMERATE_FPS);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_camera_publish_options_request_hardware_720p30_source() {
        let options = camera_publish_options(1280, 720, 30.0);
        let source = options.video_encoding.expect("camera source encoding");

        assert_eq!(options.video_encoder, VideoEncoderBackend::Hardware);
        assert_eq!(source.max_bitrate, 2_500_000);
        assert_eq!(source.max_framerate, 30.0);
        assert!(!options.simulcast);
        assert!(options.simulcast_layers.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_camera_publish_options_keep_videotoolbox_720p30_source() {
        let options = camera_publish_options(1280, 720, 30.0);
        let top = options.video_encoding.expect("camera top encoding");

        assert_eq!(options.video_encoder, VideoEncoderBackend::VideoToolbox);
        assert_eq!(top.max_bitrate, 2_500_000);
        assert_eq!(top.max_framerate, 30.0);
    }

    #[test]
    fn camera_and_share_publishes_keep_their_distinct_encoding_shapes() {
        let camera = camera_publish_options(1280, 720, 30.0);
        assert!(!camera.simulcast);
        assert!(camera.simulcast_layers.is_none());

        for (ladder, expected_len) in [
            (FullShareSimulcastLadder::Legacy, 2),
            (FullShareSimulcastLadder::Raised, 2),
            (FullShareSimulcastLadder::TwoRung, 1),
        ] {
            let layers = window_publish_options(1280, 720, ShareQuality::Full, ladder)
                .simulcast_layers
                .expect("full share must provide explicit simulcast layers");
            assert_eq!(layers.len(), expected_len, "{ladder:?}");
            assert!(
                layers
                    .iter()
                    .all(|layer| layer.width < 1280 && layer.height < 720),
                "{ladder:?}: every preset must sit below the source"
            );
            assert!(
                layers.windows(2).all(|pair| {
                    pair[0].width < pair[1].width && pair[0].height < pair[1].height
                }),
                "{ladder:?}: lower presets must be ordered smallest-first"
            );
        }
    }

    #[test]
    fn capture_resolution_caps_match_h264_guardrail() {
        assert_eq!(
            CaptureResolution::P1080.explicit_long_edge_cap(),
            Some(1920)
        );
        assert_eq!(
            CaptureResolution::P1440.explicit_long_edge_cap(),
            Some(2560)
        );
        assert_eq!(
            CaptureResolution::Uhd4k.explicit_long_edge_cap(),
            Some(3840)
        );
        assert!(CaptureResolution::Uhd4k.long_edge_cap_for_native(8192) < 4096);
        assert_eq!(
            CaptureResolution::Auto.long_edge_cap_for_native(8192),
            VIDEO_TOOLBOX_H264_MAX_LONG_EDGE
        );
    }

    #[test]
    fn reduced_window_publish_options_keep_the_stable_simulcast_layout() {
        for (ladder, expected_len) in [
            (FullShareSimulcastLadder::Legacy, 2),
            (FullShareSimulcastLadder::Raised, 2),
            (FullShareSimulcastLadder::TwoRung, 1),
        ] {
            let options = window_publish_options(1920, 1080, ShareQuality::Reduced, ladder);

            // #181: Reduced remains browser-compatible while High is preferred
            // whenever the remote advertises the High-family capability.
            assert_eq!(
                options.h264_profile_preference,
                H264ProfilePreference::HighFirst
            );
            assert!(options.simulcast);
            assert_eq!(
                options.simulcast_layers.as_ref().map(Vec::len),
                Some(expected_len)
            );

            let reduced_encoding = options
                .video_encoding
                .as_ref()
                .expect("reduced share still needs an explicit top-layer ceiling");
            // #907: one formula on both platforms now. At 1920x1080/4fps the
            // raw bpp formula floors at 4 Mbps (below its own minimum),
            // halved by the Reduced branch to 2 Mbps -- well under the
            // budget regardless of ladder, so `budgeted_top_bitrate` never
            // engages here.
            assert_eq!(reduced_encoding.max_bitrate, 2_000_000);
            assert_eq!(reduced_encoding.max_framerate, 4.0);
        }
    }

    #[test]
    fn live_quality_layer_parameters_preserve_rids_and_change_caps() {
        let full =
            ShareQuality::Full.layer_parameters(1920, 1080, FullShareSimulcastLadder::Legacy);
        let reduced =
            ShareQuality::Reduced.layer_parameters(1920, 1080, FullShareSimulcastLadder::Legacy);

        assert_eq!(
            full.iter()
                .map(|layer| layer.rid.as_str())
                .collect::<Vec<_>>(),
            vec!["q", "h", "f"]
        );
        assert_eq!(
            reduced
                .iter()
                .map(|layer| layer.max_framerate)
                .collect::<Vec<_>>(),
            vec![4.0, 4.0, 4.0]
        );
        assert!(reduced[2].max_bitrate < full[2].max_bitrate);
    }

    #[test]
    fn live_encoding_shape_check_rejects_a_collapsed_small_window_layer_set() {
        // The vendored SDK derives its real RID assignment from pixel
        // dimensions and can collapse to fewer live encodings for a small
        // window (e.g. only "q" and "h" survive, no "f") -- a live update
        // targeting all three RIDs must fail closed rather than silently
        // no-op the missing layer's cap.
        let updates =
            ShareQuality::Full.layer_parameters(1920, 1080, FullShareSimulcastLadder::Legacy);
        assert_eq!(
            updates.iter().map(|u| u.rid.as_str()).collect::<Vec<_>>(),
            vec!["q", "h", "f"]
        );

        let full_live_rids: std::collections::HashSet<String> =
            ["q".to_string(), "h".to_string(), "f".to_string()].into();
        assert!(super::live_encoding_shape_covers_updates(
            &full_live_rids,
            &updates
        ));

        let collapsed_live_rids: std::collections::HashSet<String> =
            ["q".to_string(), "h".to_string()].into();
        assert!(!super::live_encoding_shape_covers_updates(
            &collapsed_live_rids,
            &updates
        ));

        let single_layer_live_rids: std::collections::HashSet<String> = ["q".to_string()].into();
        assert!(!super::live_encoding_shape_covers_updates(
            &single_layer_live_rids,
            &updates
        ));
    }

    #[test]
    fn two_rung_quality_updates_only_name_published_rids() {
        for ladder in [FullShareSimulcastLadder::TwoRung] {
            let updates = ShareQuality::Full.layer_parameters(1920, 1080, ladder);
            assert_eq!(
                updates
                    .iter()
                    .map(|update| update.rid.as_str())
                    .collect::<Vec<_>>(),
                vec!["q", "h"],
                "{ladder:?}: with one lower preset, q is LOW and h is the top for both MEDIUM and HIGH"
            );

            let published_rids: std::collections::HashSet<String> =
                ["q".to_string(), "h".to_string()].into();
            assert!(super::live_encoding_shape_covers_updates(
                &published_rids,
                &updates
            ));
            assert!(
                !updates.iter().any(|update| update.rid == "f"),
                "{ladder:?}: a two-rung quality update must never name an unpublished f RID"
            );
        }
    }

    #[test]
    fn share_ladder_values_are_explicit_and_invalid_values_fail() {
        assert_eq!(
            FullShareSimulcastLadder::from_env_value("legacy").unwrap(),
            FullShareSimulcastLadder::Legacy
        );
        assert_eq!(
            FullShareSimulcastLadder::from_env_value("legacy-bottom30").unwrap(),
            FullShareSimulcastLadder::LegacyBottom30
        );
        assert_eq!(
            FullShareSimulcastLadder::from_env_value("raised").unwrap(),
            FullShareSimulcastLadder::Raised
        );
        assert_eq!(
            FullShareSimulcastLadder::from_env_value("two-rung").unwrap(),
            FullShareSimulcastLadder::TwoRung
        );
        assert_eq!(
            FullShareSimulcastLadder::from_env_value("high-only").unwrap(),
            FullShareSimulcastLadder::HighOnly
        );
        assert_eq!(
            FullShareSimulcastLadder::from_env_value("reduced-q").unwrap(),
            FullShareSimulcastLadder::ReducedQ
        );
        let default_error = FullShareSimulcastLadder::from_env_value("default")
            .expect_err("default must not silently select a different ladder");
        assert!(default_error
            .to_string()
            .contains("default is no longer accepted"));
        assert!(default_error
            .to_string()
            .contains("legacy or two-rung explicitly"));
        let error = FullShareSimulcastLadder::from_env_value("three-rung")
            .expect_err("an unsupported ladder must stop publication");
        assert!(error.to_string().contains(PETAL_SHARE_LADDER_ENV));
        assert!(error
            .to_string()
            .contains("legacy, legacy-bottom30, raised, two-rung, high-only, or reduced-q"));
    }

    #[test]
    fn legacy_bottom30_differs_from_legacy_only_in_bottom_rung_framerate() {
        // #613: this variant exists to separate two confounded variables --
        // bottom-rung SIZE from bottom-rung CADENCE. If it ever differs from
        // `legacy` in any other field, it stops answering that question while
        // still looking like a valid comparison.
        let base = full_share_simulcast_layers(1684, 1000, FullShareSimulcastLadder::Legacy);
        let bumped =
            full_share_simulcast_layers(1684, 1000, FullShareSimulcastLadder::LegacyBottom30);
        assert_eq!(base.len(), bumped.len());
        for (i, (a, b)) in base.iter().zip(bumped.iter()).enumerate() {
            assert_eq!(a.width, b.width, "rung {i} width must match");
            assert_eq!(a.height, b.height, "rung {i} height must match");
            assert_eq!(
                a.encoding.max_bitrate, b.encoding.max_bitrate,
                "rung {i} bitrate must match -- only cadence may change"
            );
        }
        assert_eq!(
            base[0].encoding.max_framerate,
            FULL_SIMULCAST_QUARTER_MAX_FRAMERATE_FPS
        );
        assert_eq!(
            bumped[0].encoding.max_framerate,
            FULL_SIMULCAST_HALF_MAX_FRAMERATE_FPS
        );
    }

    #[test]
    fn windows_share_policy_forces_single_full_resolution_encoding() {
        let effective = effective_full_share_ladder(FullShareSimulcastLadder::TwoRung);
        #[cfg(target_os = "windows")]
        assert_eq!(effective, FullShareSimulcastLadder::HighOnly);
        #[cfg(not(target_os = "windows"))]
        assert_eq!(effective, FullShareSimulcastLadder::TwoRung);
    }

    #[test]
    fn unset_share_ladder_uses_the_two_rung_default() {
        let previous = std::env::var_os(PETAL_SHARE_LADDER_ENV);
        std::env::remove_var(PETAL_SHARE_LADDER_ENV);

        assert_eq!(
            FullShareSimulcastLadder::from_env().unwrap(),
            FullShareSimulcastLadder::TwoRung
        );

        if let Some(previous) = previous {
            std::env::set_var(PETAL_SHARE_LADDER_ENV, previous);
        }
    }

    #[test]
    fn video_toolbox_size_guard_allows_cap_and_rejects_oversize() {
        assert!(validate_video_toolbox_h264_size(4096, 2304).is_ok());
        assert!(matches!(
            validate_video_toolbox_h264_size(4097, 2304),
            Err(RoomConnectionError::InvalidVideoConfig(_))
        ));
    }

    /// Lockstep with the web client's `trackNameForCamera()`
    /// (web-harness/src/trackNames.ts) — same cases its own tests pin.
    #[test]
    fn camera_track_name_matches_web_client_slugging() {
        assert_eq!(camera_track_name("Jordan Kim!"), "petal-camera-jordan-kim");
        assert_eq!(
            camera_track_name("637511f2-851a-47f8-b043-823656bfc54b"),
            "petal-camera-637511f2-851a-47f8-b043-823656bfc54b"
        );
        assert_eq!(camera_track_name("___"), "petal-camera-anon");
        assert_eq!(camera_track_name(""), "petal-camera-anon");
        assert_eq!(
            camera_track_name("--Web User 9--"),
            "petal-camera-web-user-9"
        );
    }

    #[test]
    fn track_names_match_shared_contract_fixture() {
        let fixture = contract_fixture();
        for vector in fixture.window_tracks {
            assert_eq!(track_name_for_window(vector.window_id), vector.track_name);
            assert_eq!(
                window_id_from_track_name(&vector.track_name),
                Some(vector.window_id)
            );
        }
        for vector in fixture.camera_tracks {
            assert_eq!(camera_track_name(&vector.identity), vector.track_name);
            // Camera slugs must NEVER parse as window ids — the subscriber's
            // compositor feed keys off `window_id_from_track_name`'s EXACT
            // `petal-window-<id>` shape precisely so remote cameras stay on
            // the gallery bridge instead of becoming compositor windows.
            assert_eq!(
                window_id_from_track_name(&vector.track_name),
                None,
                "camera track {} must not parse as a window id",
                vector.track_name
            );
        }
        let source_kind = fixture.source_kind_metadata;
        assert_eq!(
            shared_window_kind_from_metadata(&source_kind.metadata, source_kind.display_window_id),
            SharedSourceKind::Display
        );
        assert_eq!(
            shared_window_kind_from_metadata(&source_kind.metadata, source_kind.window_window_id),
            SharedSourceKind::Window
        );
        assert_eq!(
            shared_window_kind_from_metadata(&source_kind.metadata, source_kind.missing_window_id),
            SharedSourceKind::Window
        );
    }

    #[test]
    fn display_region_source_kind_round_trips_without_becoming_a_display_or_window() {
        assert_eq!(SharedSourceKind::DisplayRegion.as_wire(), "display_region");
        assert_eq!(
            SharedSourceKind::from_wire("display_region"),
            Some(SharedSourceKind::DisplayRegion)
        );
        assert_ne!(SharedSourceKind::DisplayRegion, SharedSourceKind::Display);
        assert_ne!(SharedSourceKind::DisplayRegion, SharedSourceKind::Window);
    }

    #[test]
    fn camera_encoding_ceiling_scales_with_resolution_and_fps() {
        assert_eq!(
            camera_video_encoding(1280, 720, 30.0).max_bitrate,
            2_500_000
        );
        assert_eq!(
            camera_video_encoding(1920, 1080, 30.0).max_bitrate,
            5_625_000
        );
        assert_eq!(
            camera_video_encoding(1280, 720, 60.0).max_bitrate,
            5_000_000
        );
        assert_eq!(
            camera_video_encoding(1920, 1080, 60.0).max_bitrate,
            11_250_000
        );
        // 4K clamps at the 16 Mbps ceiling; a low 480p15 request floors at 500 kbps.
        assert_eq!(
            camera_video_encoding(3840, 2160, 30.0).max_bitrate,
            16_000_000
        );
        assert_eq!(camera_video_encoding(640, 480, 15.0).max_bitrate, 500_000);
        assert_eq!(camera_video_encoding(1920, 1080, 30.0).max_framerate, 30.0);
        assert_eq!(camera_video_encoding(1280, 720, 60.0).max_framerate, 60.0);
        assert_eq!(camera_video_encoding(1280, 720, 120.0).max_framerate, 60.0);
    }

    #[test]
    fn the_camera_frame_rate_is_capped_at_the_accepted_ceiling() {
        // The ceiling formula multiplies by the frame rate, so an unclamped
        // value from a capture backend would raise the published ask without
        // bound. A negative rate floors at zero rather than wrapping.
        let capped = camera_video_encoding(1280, 720, CAMERA_CAPTURE_FPS_CAP);
        let over = camera_video_encoding(1280, 720, 240.0);
        assert_eq!(over.max_framerate, capped.max_framerate);
        assert_eq!(over.max_bitrate, capped.max_bitrate);
        assert_eq!(camera_video_encoding(1280, 720, -30.0).max_framerate, 0.0);
    }

    #[test]
    fn min_bitrate_floor_clamps_to_its_guard() {
        // A private key nothing else sets, so these assertions cannot depend on
        // whatever the ambient environment happens to carry.
        const KEY: &str = "PETAL_TEST_MIN_BITRATE_FLOOR_UNUSED";

        // Unset: the caller's default passes through untouched.
        assert_eq!(
            min_bitrate_floor("t", KEY, 4_000_000, 16_000_000, 2),
            Some(4_000_000)
        );
        // Above the guard: clamped, never rejected, so the congestion
        // controller always keeps room to back off.
        assert_eq!(
            min_bitrate_floor("t", KEY, 9_000_000, 8_000_000, 2),
            Some(4_000_000)
        );
        // A small ceiling scales the floor down with it.
        assert_eq!(
            min_bitrate_floor("t", KEY, 4_000_000, 1_000_000, 2),
            Some(500_000)
        );
        // A ceiling too small to halve yields no floor at all, which leaves the
        // wire output exactly as it was before any floor existed.
        assert_eq!(min_bitrate_floor("t", KEY, 4_000_000, 1, 2), None);
        // A divisor of 1 lets the floor reach the ceiling: that is the window
        // share's own guard, and the camera must not be able to reach it.
        assert_eq!(
            clamp_min_bitrate_floor("t", 12_000_000, 16_000_000, 1),
            Some(12_000_000)
        );
        assert_eq!(
            clamp_min_bitrate_floor("t", 12_000_000, 16_000_000, 2),
            Some(8_000_000)
        );
    }

    #[test]
    fn camera_publish_options_carry_a_bounded_allocation_floor() {
        let options = camera_publish_options(1280, 720, 30.0);
        let ceiling = options
            .video_encoding
            .as_ref()
            .expect("camera ceiling")
            .max_bitrate;
        assert_eq!(ceiling, CAMERA_MAX_BITRATE_BPS);
        if !cfg!(target_os = "windows") {
            // macOS keeps its camera exactly as it was: no floor on the wire.
            assert_eq!(options.min_bitrate, None);
            return;
        }
        // Only assert the default when no override is in the environment, so
        // this documents the shipped value without being env-flaky.
        if std::env::var(PETAL_CAMERA_MIN_BITRATE_ENV).is_err() {
            assert_eq!(
                options.min_bitrate,
                Some(ceiling / MIN_BITRATE_CEILING_DIVISOR)
            );
        }
        assert!(options.min_bitrate.unwrap_or(0) <= ceiling / MIN_BITRATE_CEILING_DIVISOR);
    }

    #[test]
    fn a_camera_ceiling_too_small_to_halve_carries_no_floor() {
        // A 500 kbps floor is useful; a 0 bps one would read as "enabled" while
        // pinning nothing, so the ceiling that cannot be halved yields None.
        assert_eq!(camera_min_bitrate_bps(1), None);
        assert_eq!(camera_min_bitrate_bps(0), None);
        assert_eq!(camera_min_bitrate_bps(1_000_000), Some(500_000));
    }

    #[test]
    fn camera_encoding_is_720p_friendly_but_below_focused_share_budget() {
        let camera = camera_video_encoding(1280, 720, 30.0);
        let focused_share = ShareQuality::Full.video_encoding(1280, 720);

        assert_eq!(camera.max_bitrate, CAMERA_MAX_BITRATE_BPS);
        assert_eq!(camera.max_framerate, 30.0);
        assert!(
            camera.max_bitrate < focused_share.max_bitrate,
            "camera should stay below the focused screenshare budget"
        );
    }

    /// NV12 U/V interleave order pin (the NV analogue of the #24 trap):
    /// a solid color with DISTINCT U≠V must land on the right planes through
    /// `rs_NV12ToI420`; `rs_NV21ToI420` misuse would swap them and fail this.
    #[test]
    fn nv12_uv_order_lands_on_correct_i420_planes() {
        // 2x2 solid "red-ish": Y=82, U=90, V=240 (BT.601 red).
        let y = [82u8; 4];
        let uv = [90u8, 240u8]; // NV12: U first, then V
        let mut out_y = [0u8; 4];
        let mut out_u = [0u8; 1];
        let mut out_v = [0u8; 1];
        assert!(convert_nv12_to_i420(
            &y, 2, &uv, 2, &mut out_y, 2, &mut out_u, 1, &mut out_v, 1, 2, 2,
        ));
        assert_eq!(out_y[0], 82, "Y plane must copy through");
        assert_eq!(
            out_u[0], 90,
            "U must come from the FIRST interleaved byte (NV12)"
        );
        assert_eq!(
            out_v[0], 240,
            "V must come from the SECOND interleaved byte (NV12)"
        );
    }

    /// Same naming trap, pinned at the helper used by window-share NV12
    /// payloads (#178): this helper must keep calling `rs_NV12ToI420`.
    #[test]
    fn window_nv12_payload_helper_uses_nv12_not_nv21_order() {
        let y = [82u8; 4];
        let uv = [90u8, 240u8];
        let mut out_y = [0u8; 4];
        let mut out_u = [0u8; 1];
        let mut out_v = [0u8; 1];

        assert!(convert_nv12_to_i420(
            &y, 2, &uv, 2, &mut out_y, 2, &mut out_u, 1, &mut out_v, 1, 2, 2,
        ));

        assert_eq!(out_y, y);
        assert_eq!(out_u[0], 90, "window NV12 U byte must not be read as V");
        assert_eq!(out_v[0], 240, "window NV12 V byte must not be read as U");
    }

    #[test]
    fn nv12_layout_rejects_invalid_dimensions_strides_and_plane_extents() {
        let y = [1u8; 16];
        let uv = [2u8; 8];
        let mut out_y = [0u8; 16];
        let mut out_u = [0u8; 4];
        let mut out_v = [0u8; 4];

        let mut convert = |y: &[u8], ys, uv: &[u8], uvs, width, height| {
            convert_nv12_to_i420(
                y, ys, uv, uvs, &mut out_y, 4, &mut out_u, 2, &mut out_v, 2, width, height,
            )
        };

        assert!(!convert(&y, 4, &uv, 4, 0, 4));
        assert!(!convert(&y, 4, &uv, 4, 4, 0));
        assert!(!convert(&y, 3, &uv, 4, 4, 4));
        assert!(!convert(&y, 4, &uv, 3, 4, 4));
        assert!(!convert(&y[..15], 4, &uv, 4, 4, 4));
        assert!(!convert(&y, 4, &uv[..7], 4, 4, 4));
        // A larger plane with the old geometry must not be treated as a
        // valid smaller frame: using the old stride would offset every row
        // after the first in the interleaved UV plane (#495).
        assert!(!convert(&[1u8; 32], 4, &[2u8; 16], 4, 4, 4));
        assert!(!convert(&[], u32::MAX, &[], u32::MAX, u32::MAX - 1, 2));
    }

    #[test]
    fn nv12_layout_accepts_padded_source_rows_when_extent_matches() {
        let y = [82u8; 32];
        let uv = [
            90u8, 240, 90, 240, 90, 240, 90, 240, 90, 240, 90, 240, 90, 240, 90, 240,
        ];
        let mut out_y = [0u8; 16];
        let mut out_u = [0u8; 4];
        let mut out_v = [0u8; 4];

        assert!(convert_nv12_to_i420(
            &y, 8, &uv, 8, &mut out_y, 4, &mut out_u, 2, &mut out_v, 2, 4, 4,
        ));
        assert_eq!(out_y, [82; 16]);
        assert_eq!(out_u, [90; 4]);
        assert_eq!(out_v, [240; 4]);
    }

    #[test]
    fn nv12_layout_accepts_odd_dimensions_with_ceil_chroma_extents() {
        let y = [82u8; 9];
        let uv = [90u8, 240, 90, 240, 90, 240, 90, 240];
        let mut out_y = [0u8; 9];
        let mut out_u = [0u8; 4];
        let mut out_v = [0u8; 4];
        assert!(convert_nv12_to_i420(
            &y, 3, &uv, 4, &mut out_y, 3, &mut out_u, 2, &mut out_v, 2, 3, 3,
        ));
        assert_eq!(out_y, y);
        assert_eq!(out_u, [90; 4]);
        assert_eq!(out_v, [240; 4]);
    }

    #[test]
    fn nv12_layout_rejects_short_destination_planes() {
        let y = [1u8; 16];
        let uv = [2u8; 8];
        let mut short_y = [0u8; 15];
        let mut out_u = [0u8; 4];
        let mut out_v = [0u8; 4];
        assert!(!convert_nv12_to_i420(
            &y,
            4,
            &uv,
            4,
            &mut short_y,
            4,
            &mut out_u,
            2,
            &mut out_v,
            2,
            4,
            4,
        ));
    }

    #[test]
    fn nv12_normalization_initializes_vector_tail_after_tight_final_row() {
        let src = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let mut padded = Vec::new();
        let stride = fill_padded_nv12_plane(&mut padded, &src, 4, 4, 2).expect("valid tight plane");
        assert!(stride >= 4 + 64);
        assert_eq!(&padded[..4], &[1, 2, 3, 4]);
        assert_eq!(&padded[stride..stride + 4], &[5, 6, 7, 8]);
        assert!(padded[4..stride].iter().all(|byte| *byte == 0));
        assert!(padded[stride + 4..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn nv12_scratch_reuses_allocations_and_reinitializes_padding() {
        let mut scratch = Nv12Scratch::default();
        let src = [7u8; 16];
        let stride = fill_padded_nv12_plane(&mut scratch.y, &src, 4, 4, 4).unwrap();
        let ptr = scratch.y.as_ptr();
        let capacity = scratch.y.capacity();
        scratch.y[4] = 99;
        assert_eq!(
            fill_padded_nv12_plane(&mut scratch.y, &src, 4, 4, 4),
            Some(stride)
        );
        assert_eq!(scratch.y.as_ptr(), ptr);
        assert_eq!(scratch.y.capacity(), capacity);
        assert_eq!(scratch.y[4], 0, "reused SIMD padding must be reinitialized");
    }

    #[test]
    fn nv12_conversion_is_stable_under_concurrent_tight_plane_reuse() {
        let workers = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..500 {
                        let y = [82u8; 16];
                        let uv = [90u8, 240, 90, 240, 90, 240, 90, 240];
                        let mut out_y = [0u8; 16];
                        let mut out_u = [0u8; 4];
                        let mut out_v = [0u8; 4];
                        assert!(convert_nv12_to_i420(
                            &y, 4, &uv, 4, &mut out_y, 4, &mut out_u, 2, &mut out_v, 2, 4, 4,
                        ));
                        assert_eq!(out_y, y);
                        assert_eq!(out_u, [90; 4]);
                        assert_eq!(out_v, [240; 4]);
                    }
                })
            })
            .collect::<Vec<_>>();
        for worker in workers {
            worker.join().expect("conversion worker must not panic");
        }
    }

    /// Architecture-independent scalar model of NV12 -> I420: copy the visible
    /// Y rows, then deinterleave UV into separate U/V planes. `libyuv`'s
    /// `NV12ToI420` selects a different vector kernel per architecture (NEON on
    /// aarch64, SSE2/AVX2 on x86_64), so the only way to know both kernels
    /// agree on this codebase's real strides is to check both against one
    /// scalar definition. See #549.
    fn scalar_nv12_to_i420(
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
        width: usize,
        height: usize,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        let mut out_y = vec![0u8; width * height];
        let mut out_u = vec![0u8; chroma_width * chroma_height];
        let mut out_v = vec![0u8; chroma_width * chroma_height];
        for row in 0..height {
            let src = row * y_stride;
            out_y[row * width..(row + 1) * width].copy_from_slice(&y[src..src + width]);
        }
        for row in 0..chroma_height {
            for col in 0..chroma_width {
                let src = (row * uv_stride) + (col * 2);
                out_u[(row * chroma_width) + col] = uv[src];
                out_v[(row * chroma_width) + col] = uv[src + 1];
            }
        }
        (out_y, out_u, out_v)
    }

    /// Single-pixel vertical stripes plus a diagonal: the hardest edge content
    /// for a vectorized deinterleave to get right, and the content whose
    /// corruption reads as "jaggy" video.
    fn hard_edge_nv12_source(
        width: usize,
        height: usize,
        y_stride: usize,
        uv_stride: usize,
    ) -> (Vec<u8>, Vec<u8>) {
        let chroma_height = height.div_ceil(2);
        let mut y = vec![0u8; y_stride * height];
        let mut uv = vec![0u8; uv_stride * chroma_height];
        for row in 0..height {
            for col in 0..width {
                let stripe = if col % 2 == 0 { 16u8 } else { 235u8 };
                let diagonal = if (row + col) % 32 == 0 { 128 } else { stripe };
                y[(row * y_stride) + col] = diagonal;
            }
        }
        for row in 0..chroma_height {
            for col in 0..width.div_ceil(2) {
                let base = (row * uv_stride) + (col * 2);
                uv[base] = ((col * 3) % 251) as u8;
                uv[base + 1] = ((row * 7) + 1) as u8;
            }
        }
        (y, uv)
    }

    fn i420_planes_from_conversion(
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
        width: usize,
        height: usize,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        let mut out_y = vec![0u8; width * height];
        let mut out_u = vec![0u8; chroma_width * chroma_height];
        let mut out_v = vec![0u8; chroma_width * chroma_height];
        assert!(convert_nv12_to_i420(
            y,
            y_stride as u32,
            uv,
            uv_stride as u32,
            &mut out_y,
            width as u32,
            &mut out_u,
            chroma_width as u32,
            &mut out_v,
            chroma_width as u32,
            width as u32,
            height as u32,
        ));
        (out_y, out_u, out_v)
    }

    /// #549: the published camera path is NV12 -> I420 -> encoder. If the
    /// x86_64 `libyuv` kernel disagreed with the aarch64 one on any pixel, an
    /// Intel-origin webcam would carry exactly the comb/edge artifacts the
    /// issue describes. Run under both `--target aarch64-apple-darwin` and
    /// `--target x86_64-apple-darwin` to compare the two kernels.
    #[test]
    fn nv12_to_i420_matches_scalar_reference_for_hard_edges() {
        // Camera-realistic geometry, odd geometry, and a padded source stride
        // (CoreVideo pads rows; AVFoundation camera buffers routinely do).
        let cases: [(usize, usize, usize, usize); 4] = [
            (1280, 720, 1280, 1280),
            (1280, 720, 1344, 1344),
            (1281, 721, 1408, 1408),
            (17, 9, 32, 32),
        ];
        for (width, height, y_stride, uv_stride) in cases {
            let (y, uv) = hard_edge_nv12_source(width, height, y_stride, uv_stride);
            let actual = i420_planes_from_conversion(&y, y_stride, &uv, uv_stride, width, height);
            let expected = scalar_nv12_to_i420(&y, y_stride, &uv, uv_stride, width, height);
            assert_eq!(
                actual.0, expected.0,
                "Y plane mismatch at {width}x{height} (y_stride {y_stride})"
            );
            assert_eq!(
                actual.1, expected.1,
                "U plane mismatch at {width}x{height} (uv_stride {uv_stride})"
            );
            assert_eq!(
                actual.2, expected.2,
                "V plane mismatch at {width}x{height} (uv_stride {uv_stride})"
            );
        }
    }

    /// Positive control for the test above: prove the comparison actually
    /// detects a single corrupted chroma byte, so a passing run is evidence of
    /// correctness rather than evidence of a blind assertion.
    #[test]
    fn nv12_reference_comparison_detects_single_byte_corruption() {
        let (width, height, y_stride, uv_stride) = (1280usize, 720usize, 1280usize, 1280usize);
        let (y, uv) = hard_edge_nv12_source(width, height, y_stride, uv_stride);
        let baseline = scalar_nv12_to_i420(&y, y_stride, &uv, uv_stride, width, height);

        let mut corrupted_uv = uv.clone();
        let victim = (height / 4) * uv_stride + (width / 2);
        corrupted_uv[victim] = corrupted_uv[victim].wrapping_add(37);
        let corrupted =
            i420_planes_from_conversion(&y, y_stride, &corrupted_uv, uv_stride, width, height);
        assert_eq!(corrupted.0, baseline.0, "Y plane must be untouched");
        assert_ne!(
            corrupted.1, baseline.1,
            "a corrupted UV byte must change the U plane -- otherwise the \
             cross-architecture comparison above proves nothing"
        );
    }

    #[test]
    fn bgra_layout_accepts_tight_and_padded_source_rows() {
        let tight_src = [0u8; 32];
        let tight_y = [0u8; 8];
        let tight_u = [0u8; 2];
        let tight_v = [0u8; 2];
        assert!(
            validated_bgra_layout(&tight_src, 16, &tight_y, 4, &tight_u, 2, &tight_v, 2, 4, 2,)
                .is_some()
        );

        let padded_src = [0u8; 80];
        let padded_y = [0u8; 24];
        let padded_u = [0u8; 6];
        let padded_v = [0u8; 6];
        assert!(validated_bgra_layout(
            &padded_src,
            20,
            &padded_y,
            6,
            &padded_u,
            3,
            &padded_v,
            3,
            4,
            4,
        )
        .is_some());
    }

    #[test]
    fn bgra_layout_accepts_odd_dimensions_with_ceil_chroma_extents() {
        let src = [0u8; 36];
        let y = [0u8; 9];
        let u = [0u8; 4];
        let v = [0u8; 4];
        assert!(validated_bgra_layout(&src, 12, &y, 3, &u, 2, &v, 2, 3, 3,).is_some());
    }

    #[test]
    fn bgra_layout_rejects_byte_short_and_byte_long_source_extents() {
        let exact_src = [0u8; 16];
        let long_src = [0u8; 17];
        let y = [0u8; 4];
        let u = [0u8; 1];
        let v = [0u8; 1];

        assert!(validated_bgra_layout(&exact_src[..15], 8, &y, 2, &u, 1, &v, 1, 2, 2,).is_none());
        assert!(validated_bgra_layout(&long_src, 8, &y, 2, &u, 1, &v, 1, 2, 2).is_none());
    }

    #[test]
    fn bgra_layout_rejects_zero_and_out_of_range_dimensions_and_strides() {
        let src = [0u8; 4];
        let y = [0u8; 1];
        let u = [0u8; 1];
        let v = [0u8; 1];
        let validate = |src_stride, dst_stride_y, dst_stride_u, dst_stride_v, width, height| {
            validated_bgra_layout(
                &src,
                src_stride,
                &y,
                dst_stride_y,
                &u,
                dst_stride_u,
                &v,
                dst_stride_v,
                width,
                height,
            )
        };

        assert!(validate(4, 1, 1, 1, 0, 1).is_none());
        assert!(validate(4, 1, 1, 1, 1, 0).is_none());
        assert!(validate(4, 1, 1, 1, i32::MAX as u32 + 1, 1).is_none());
        assert!(validate(4, 1, 1, 1, 1, i32::MAX as u32 + 1).is_none());
        assert!(validate(i32::MAX as usize + 1, 1, 1, 1, 1, 1).is_none());
        assert!(validate(usize::MAX, 1, 1, 1, 1, 1).is_none());
        assert!(validate(4, u32::MAX, 1, 1, 1, 1).is_none());
        assert!(validate(4, 1, u32::MAX, 1, 1, 1).is_none());
        assert!(validate(4, 1, 1, u32::MAX, 1, 1).is_none());
        assert!(validate((i32::MAX / 2) as usize + 1, 1, 1, 1, 1, 2).is_none());
        assert!(validate(4, (i32::MAX / 2) as u32 + 1, 1, 1, 1, 2).is_none());
    }

    #[test]
    fn bgra_layout_rejects_source_and_destination_stride_mismatches() {
        let src = [0u8; 64];
        let short_stride_src = [0u8; 60];
        let y = [0u8; 16];
        let u = [0u8; 4];
        let v = [0u8; 4];

        assert!(validated_bgra_layout(&short_stride_src, 15, &y, 4, &u, 2, &v, 2, 4, 4,).is_none());
        assert!(validated_bgra_layout(&src, 16, &y, 3, &u, 2, &v, 2, 4, 4).is_none());
        assert!(validated_bgra_layout(&src, 16, &y, 4, &u, 1, &v, 2, 4, 4).is_none());
        assert!(validated_bgra_layout(&src, 16, &y, 4, &u, 2, &v, 1, 4, 4).is_none());
    }

    #[test]
    fn bgra_layout_rejects_each_short_destination_plane() {
        let src = [0u8; 64];
        let y = [0u8; 16];
        let u = [0u8; 4];
        let v = [0u8; 4];

        assert!(validated_bgra_layout(&src, 16, &y[..15], 4, &u, 2, &v, 2, 4, 4).is_none());
        assert!(validated_bgra_layout(&src, 16, &y, 4, &u[..3], 2, &v, 2, 4, 4).is_none());
        assert!(validated_bgra_layout(&src, 16, &y, 4, &u, 2, &v[..3], 2, 4, 4).is_none());

        let padded_src = [0u8; 80];
        let padded_y = [0u8; 24];
        let padded_u = [0u8; 6];
        let padded_v = [0u8; 6];
        assert!(validated_bgra_layout(
            &padded_src,
            20,
            &padded_y[..23],
            6,
            &padded_u,
            3,
            &padded_v,
            3,
            4,
            4,
        )
        .is_none());
        assert!(validated_bgra_layout(
            &padded_src,
            20,
            &padded_y,
            6,
            &padded_u[..5],
            3,
            &padded_v,
            3,
            4,
            4,
        )
        .is_none());
        assert!(validated_bgra_layout(
            &padded_src,
            20,
            &padded_y,
            6,
            &padded_u,
            3,
            &padded_v[..5],
            3,
            4,
            4,
        )
        .is_none());
    }

    #[test]
    fn malformed_bgra_conversion_is_rejected_before_both_bt601_ffi_paths() {
        let src = [0u8; 15];
        for profile in [
            VideoColorProfile::BT601_VIDEO,
            VideoColorProfile {
                range: video_color::PixelRange::Full,
                ..VideoColorProfile::BT601_VIDEO
            },
        ] {
            let mut y = [0x11u8; 4];
            let mut u = [0x22u8; 1];
            let mut v = [0x33u8; 1];
            assert!(!convert_apple_bgra_to_i420(
                &src, 8, &mut y, 2, &mut u, 1, &mut v, 1, 2, 2, profile,
            ));
            assert_eq!(y, [0x11; 4]);
            assert_eq!(u, [0x22; 1]);
            assert_eq!(v, [0x33; 1]);
        }
    }

    /// Pins the libyuv naming trap (issue #24): Apple-BGRA bytes
    /// (B,G,R,A) through `rs_ARGBToI420` must land on the correct YUV
    /// values. With the old `rs_BGRAToI420` call, the opaque alpha byte was
    /// read as BLUE, tinting every real share blue/purple — this test fails
    /// loudly if anyone "fixes" the call back by its misleading name.
    #[cfg(target_os = "macos")]
    #[test]
    fn apple_bgra_bytes_convert_to_correct_yuv_channels() {
        // 2x2 image, one solid color per conversion pass keeps the U/V
        // subsampling (one U+V per 2x2 block) exact.
        // (name, [B,G,R,A], expected (Y,U,V) per BT.601 studio swing ±2)
        let cases: [(&str, [u8; 4], (i32, i32, i32)); 4] = [
            ("red", [0, 0, 255, 255], (82, 90, 240)),
            ("green", [0, 255, 0, 255], (145, 54, 34)),
            ("blue", [255, 0, 0, 255], (41, 240, 110)),
            ("dark gray", [48, 48, 48, 255], (57, 128, 128)),
        ];
        for (name, px, (ey, eu, ev)) in cases {
            let src: Vec<u8> = px.repeat(4); // 2x2 pixels, stride 8
            let mut y = [0u8; 4];
            let mut u = [0u8; 1];
            let mut v = [0u8; 1];
            unsafe {
                yuv_sys::rs_ARGBToI420(
                    src.as_ptr(),
                    8,
                    y.as_mut_ptr(),
                    2,
                    u.as_mut_ptr(),
                    1,
                    v.as_mut_ptr(),
                    1,
                    2,
                    2,
                );
            }
            let (ay, au, av) = (y[0] as i32, u[0] as i32, v[0] as i32);
            for (chan, actual, expected) in [("Y", ay, ey), ("U", au, eu), ("V", av, ev)] {
                assert!(
                    (actual - expected).abs() <= 2,
                    "{name}: {chan} = {actual}, expected ~{expected} — channel order is wrong \
                     (libyuv-'ARGB' == Apple-BGRA; see module doc / issue #24)"
                );
            }
        }
    }

    #[test]
    fn apple_bgra_vectors_distinguish_bt601_and_bt709_matrices() {
        let red = video_color::apple_bgra_to_rgb8([0, 0, 255, 255]);
        assert_eq!(
            video_color::rgb_to_ycbcr_8bit(red, VideoColorProfile::BT601_VIDEO),
            video_color::YCbCr8 {
                y: 81,
                cb: 90,
                cr: 240
            }
        );
        assert_eq!(
            video_color::rgb_to_ycbcr_8bit(
                red,
                VideoColorProfile {
                    primaries: video_color::ColorPrimaries::Bt709,
                    transfer: video_color::TransferFunction::Bt709,
                    matrix: video_color::MatrixCoefficients::Bt709,
                    range: video_color::PixelRange::Video,
                }
            ),
            video_color::YCbCr8 {
                y: 63,
                cb: 102,
                cr: 240
            }
        );
    }

    #[test]
    fn conversion_selector_only_uses_supported_libyuv_paths() {
        assert_eq!(
            apple_bgra_to_i420_conversion(VideoColorProfile::BT601_VIDEO),
            AppleBgraToI420Conversion::Bt601VideoRange
        );
        assert_eq!(
            apple_bgra_to_i420_conversion(VideoColorProfile {
                range: video_color::PixelRange::Full,
                ..VideoColorProfile::BT601_VIDEO
            }),
            AppleBgraToI420Conversion::Bt601FullRange
        );
        assert_eq!(
            apple_bgra_to_i420_conversion(VideoColorProfile::SRGB_BT709_FULL),
            AppleBgraToI420Conversion::Bt709FullRange
        );
        assert_eq!(
            apple_bgra_to_i420_conversion(VideoColorProfile::DISPLAY_P3_BT709_FULL),
            AppleBgraToI420Conversion::Bt709FullRange
        );
        assert_eq!(
            apple_bgra_to_i420_conversion(VideoColorProfile {
                range: video_color::PixelRange::Video,
                ..VideoColorProfile::SRGB_BT709_FULL
            }),
            AppleBgraToI420Conversion::Bt709VideoRange
        );
    }

    #[test]
    fn bt709_full_range_bgra_to_i420_averages_chroma_blocks() {
        let width = 2;
        let height = 2;
        let src = [
            0, 0, 255, 255, // red
            0, 255, 0, 255, // green
            255, 0, 0, 255, // blue
            255, 255, 255, 255, // white
        ];
        let mut y = [0u8; 4];
        let mut u = [0u8; 1];
        let mut v = [0u8; 1];

        assert!(convert_apple_bgra_to_i420(
            &src,
            width * 4,
            &mut y,
            width as u32,
            &mut u,
            1,
            &mut v,
            1,
            width as u32,
            height as u32,
            VideoColorProfile::SRGB_BT709_FULL,
        ));

        let expected = [
            video_color::rgb_to_ycbcr_8bit(
                video_color::Rgb8 { r: 255, g: 0, b: 0 },
                VideoColorProfile::SRGB_BT709_FULL,
            ),
            video_color::rgb_to_ycbcr_8bit(
                video_color::Rgb8 { r: 0, g: 255, b: 0 },
                VideoColorProfile::SRGB_BT709_FULL,
            ),
            video_color::rgb_to_ycbcr_8bit(
                video_color::Rgb8 { r: 0, g: 0, b: 255 },
                VideoColorProfile::SRGB_BT709_FULL,
            ),
            video_color::rgb_to_ycbcr_8bit(
                video_color::Rgb8 {
                    r: 255,
                    g: 255,
                    b: 255,
                },
                VideoColorProfile::SRGB_BT709_FULL,
            ),
        ];
        assert_eq!(y, expected.map(|p| p.y));
        assert_eq!(
            u[0],
            ((expected.iter().map(|p| u16::from(p.cb)).sum::<u16>() + 2) / 4) as u8
        );
        assert_eq!(
            v[0],
            ((expected.iter().map(|p| u16::from(p.cr)).sum::<u16>() + 2) / 4) as u8
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bt709_video_range_round_trips_through_h420_decode() {
        let width = 6usize;
        let height = 4usize;
        let colors: [(&str, video_color::Rgb8); 6] = [
            ("red", video_color::Rgb8 { r: 255, g: 0, b: 0 }),
            ("green", video_color::Rgb8 { r: 0, g: 255, b: 0 }),
            ("blue", video_color::Rgb8 { r: 0, g: 0, b: 255 }),
            (
                "white",
                video_color::Rgb8 {
                    r: 255,
                    g: 255,
                    b: 255,
                },
            ),
            ("black", video_color::Rgb8 { r: 0, g: 0, b: 0 }),
            (
                "gray",
                video_color::Rgb8 {
                    r: 128,
                    g: 128,
                    b: 128,
                },
            ),
        ];
        let mut src = vec![0u8; width * height * 4];
        for block_y in 0..2 {
            for block_x in 0..3 {
                let (_, rgb) = colors[(block_y * 3) + block_x];
                for dy in 0..2 {
                    for dx in 0..2 {
                        let x = (block_x * 2) + dx;
                        let y = (block_y * 2) + dy;
                        let offset = ((y * width) + x) * 4;
                        src[offset] = rgb.b;
                        src[offset + 1] = rgb.g;
                        src[offset + 2] = rgb.r;
                        src[offset + 3] = 255;
                    }
                }
            }
        }

        let profile = VideoColorProfile {
            range: video_color::PixelRange::Video,
            ..VideoColorProfile::SRGB_BT709_FULL
        };
        let mut y = vec![0u8; width * height];
        let mut u = vec![0u8; (width / 2) * (height / 2)];
        let mut v = vec![0u8; (width / 2) * (height / 2)];
        assert!(convert_apple_bgra_to_i420(
            &src,
            width * 4,
            &mut y,
            width as u32,
            &mut u,
            (width / 2) as u32,
            &mut v,
            (width / 2) as u32,
            width as u32,
            height as u32,
            profile,
        ));

        let mut decoded = vec![0u8; width * height * 4];
        let rc = unsafe {
            yuv_sys::rs_H420ToARGB(
                y.as_ptr(),
                width as i32,
                u.as_ptr(),
                (width / 2) as i32,
                v.as_ptr(),
                (width / 2) as i32,
                decoded.as_mut_ptr(),
                (width * 4) as i32,
                width as i32,
                height as i32,
            )
        };
        assert_eq!(rc, 0);

        for block_y in 0..2 {
            for block_x in 0..3 {
                let (name, expected) = colors[(block_y * 3) + block_x];
                let x = block_x * 2;
                let y = block_y * 2;
                let offset = ((y * width) + x) * 4;
                let actual = video_color::apple_bgra_to_rgb8([
                    decoded[offset],
                    decoded[offset + 1],
                    decoded[offset + 2],
                    decoded[offset + 3],
                ]);
                for (channel, actual, expected) in [
                    ("r", actual.r, expected.r),
                    ("g", actual.g, expected.g),
                    ("b", actual.b, expected.b),
                ] {
                    // libyuv's fixed-point H420 inverse is not bit-exact
                    // against the floating-point BT.709 vectors pinned in
                    // video_color.rs; saturated blue/green components are
                    // the widest observed miss in yuv-sys 0.3.14.
                    assert!(
                        (i16::from(actual) - i16::from(expected)).abs() <= 12,
                        "{name} {channel}: decoded {actual}, expected {expected}"
                    );
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tagged_nv12_cv_pixel_buffer_round_trips_with_bt709_matrix() {
        let width = 6usize;
        let height = 4usize;
        let chroma_width = width / 2;
        let chroma_height = height / 2;
        let profile = VideoColorProfile {
            range: video_color::PixelRange::Video,
            ..VideoColorProfile::SRGB_BT709_FULL
        };
        let wrong_profile = VideoColorProfile::BT601_VIDEO;
        let colors: [(&str, video_color::Rgb8); 6] = [
            ("red", video_color::Rgb8 { r: 255, g: 0, b: 0 }),
            ("green", video_color::Rgb8 { r: 0, g: 255, b: 0 }),
            ("blue", video_color::Rgb8 { r: 0, g: 0, b: 255 }),
            (
                "white",
                video_color::Rgb8 {
                    r: 255,
                    g: 255,
                    b: 255,
                },
            ),
            ("black", video_color::Rgb8 { r: 0, g: 0, b: 0 }),
            (
                "gray",
                video_color::Rgb8 {
                    r: 128,
                    g: 128,
                    b: 128,
                },
            ),
        ];

        let mut expected_y = vec![0u8; width * height];
        let mut expected_u = vec![0u8; chroma_width * chroma_height];
        let mut expected_v = vec![0u8; chroma_width * chroma_height];
        for block_y in 0..chroma_height {
            for block_x in 0..chroma_width {
                let (_, rgb) = colors[(block_y * chroma_width) + block_x];
                let ycbcr = video_color::rgb_to_ycbcr_8bit(rgb, profile);
                expected_u[(block_y * chroma_width) + block_x] = ycbcr.cb;
                expected_v[(block_y * chroma_width) + block_x] = ycbcr.cr;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let x = (block_x * 2) + dx;
                        let y = (block_y * 2) + dy;
                        expected_y[(y * width) + x] = ycbcr.y;
                    }
                }
            }
        }

        let pixel_buffer = screencapturekit::cv::CVPixelBuffer::create(
            width,
            height,
            0x3432_3076, // '420v': NV12 video range, matching ScreenCaptureKit capture.
        )
        .expect("test must create a real NV12 CVPixelBuffer");
        crate::native_display::attach_video_color_profile_to_cv_pixel_buffer(
            pixel_buffer.as_ptr(),
            profile,
        );
        fill_nv12_cv_pixel_buffer(&pixel_buffer, &expected_y, &expected_u, &expected_v, width);

        let detected_profile =
            crate::capture::color_profile_for_nv12_pixel_buffer(&pixel_buffer, wrong_profile);
        assert_eq!(
            detected_profile, profile,
            "CoreVideo attachments must override the BT.601 fallback"
        );

        let payload = crate::capture::copy_nv12_payload(&pixel_buffer, None)
            .expect("real tagged CVPixelBuffer must copy through capture payload path");
        let crate::capture::CapturedFramePayload::Nv12 {
            y,
            y_stride,
            uv,
            uv_stride,
        } = payload
        else {
            panic!("NV12 pixel buffer must produce an NV12 payload");
        };

        let mut out_y = vec![0u8; width * height];
        let mut out_u = vec![0u8; chroma_width * chroma_height];
        let mut out_v = vec![0u8; chroma_width * chroma_height];
        assert!(convert_nv12_to_i420(
            &y,
            y_stride,
            &uv,
            uv_stride,
            &mut out_y,
            width as u32,
            &mut out_u,
            chroma_width as u32,
            &mut out_v,
            chroma_width as u32,
            width as u32,
            height as u32,
        ));

        assert_eq!(out_y, expected_y);
        assert_eq!(out_u, expected_u);
        assert_eq!(out_v, expected_v);

        for block_y in 0..chroma_height {
            for block_x in 0..chroma_width {
                let (name, expected_rgb) = colors[(block_y * chroma_width) + block_x];
                let i420_index = (block_y * 2 * width) + (block_x * 2);
                let chroma_index = (block_y * chroma_width) + block_x;
                let ycbcr = video_color::YCbCr8 {
                    y: out_y[i420_index],
                    cb: out_u[chroma_index],
                    cr: out_v[chroma_index],
                };
                let actual_rgb = ycbcr_to_rgb8(ycbcr, detected_profile);
                let wrong_rgb = ycbcr_to_rgb8(ycbcr, wrong_profile);

                assert_rgb_near(name, actual_rgb, expected_rgb, 2);
                if matches!(name, "red" | "green" | "blue") {
                    assert!(
                        rgb_channel_distance(wrong_rgb, expected_rgb) >= 8,
                        "{name}: BT.601 fallback decode should be measurably wrong; got {wrong_rgb:?}"
                    );
                }
            }
        }

        let mut wrong_y = vec![0u8; width * height];
        for block_y in 0..chroma_height {
            for block_x in 0..chroma_width {
                let (_, rgb) = colors[(block_y * chroma_width) + block_x];
                let ycbcr = video_color::rgb_to_ycbcr_8bit(rgb, wrong_profile);
                for dy in 0..2 {
                    for dx in 0..2 {
                        let x = (block_x * 2) + dx;
                        let y = (block_y * 2) + dy;
                        wrong_y[(y * width) + x] = ycbcr.y;
                    }
                }
            }
        }
        assert_ne!(
            out_y, wrong_y,
            "BT.709-tagged saturated patches must not match BT.601 luma"
        );
    }

    #[cfg(target_os = "macos")]
    fn fill_nv12_cv_pixel_buffer(
        pixel_buffer: &screencapturekit::cv::CVPixelBuffer,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        width: usize,
    ) {
        let mut guard = pixel_buffer
            .lock(screencapturekit::cv::CVPixelBufferLockFlags::NONE)
            .expect("test CVPixelBuffer must lock for writing");
        assert!(guard.plane_count() >= 2);
        let y_stride = guard.bytes_per_row_of_plane(0);
        let uv_stride = guard.bytes_per_row_of_plane(1);
        let y_height = guard.height_of_plane(0);
        let chroma_height = guard.height_of_plane(1);
        let chroma_width = width / 2;
        let dst_y = guard
            .base_address_of_plane_mut(0)
            .expect("test NV12 buffer must expose a writable Y plane");
        let dst_uv = guard
            .base_address_of_plane_mut(1)
            .expect("test NV12 buffer must expose a writable UV plane");

        for row in 0..y_height {
            let src = &y[(row * width)..((row + 1) * width)];
            let dst = unsafe { std::slice::from_raw_parts_mut(dst_y.add(row * y_stride), width) };
            dst.copy_from_slice(src);
        }
        for row in 0..chroma_height {
            let dst = unsafe { std::slice::from_raw_parts_mut(dst_uv.add(row * uv_stride), width) };
            for x in 0..chroma_width {
                let index = (row * chroma_width) + x;
                dst[x * 2] = u[index];
                dst[(x * 2) + 1] = v[index];
            }
        }
    }

    fn ycbcr_to_rgb8(ycbcr: video_color::YCbCr8, profile: VideoColorProfile) -> video_color::Rgb8 {
        let (kr, kb) = match profile.matrix {
            video_color::MatrixCoefficients::Bt601 => (0.2990, 0.1140),
            video_color::MatrixCoefficients::Bt709 => (0.2126, 0.0722),
        };
        let kg = 1.0 - kr - kb;
        let (y, cb, cr) = match profile.range {
            video_color::PixelRange::Video => (
                (f64::from(ycbcr.y) - 16.0) / 219.0,
                (f64::from(ycbcr.cb) - 128.0) / 224.0,
                (f64::from(ycbcr.cr) - 128.0) / 224.0,
            ),
            video_color::PixelRange::Full => (
                f64::from(ycbcr.y) / 255.0,
                (f64::from(ycbcr.cb) - 128.0) / 255.0,
                (f64::from(ycbcr.cr) - 128.0) / 255.0,
            ),
        };
        let r = y + (2.0 * (1.0 - kr) * cr);
        let b = y + (2.0 * (1.0 - kb) * cb);
        let g = (y - (kr * r) - (kb * b)) / kg;

        video_color::Rgb8 {
            r: clamp_rgb8(r),
            g: clamp_rgb8(g),
            b: clamp_rgb8(b),
        }
    }

    fn clamp_rgb8(v: f64) -> u8 {
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    }

    fn assert_rgb_near(
        name: &str,
        actual: video_color::Rgb8,
        expected: video_color::Rgb8,
        tolerance: i16,
    ) {
        for (channel, actual, expected) in [
            ("r", actual.r, expected.r),
            ("g", actual.g, expected.g),
            ("b", actual.b, expected.b),
        ] {
            assert!(
                (i16::from(actual) - i16::from(expected)).abs() <= tolerance,
                "{name} {channel}: decoded {actual}, expected {expected}"
            );
        }
    }

    fn rgb_channel_distance(a: video_color::Rgb8, b: video_color::Rgb8) -> i16 {
        [
            (i16::from(a.r) - i16::from(b.r)).abs(),
            (i16::from(a.g) - i16::from(b.g)).abs(),
            (i16::from(a.b) - i16::from(b.b)).abs(),
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
    }

    #[test]
    #[ignore = "manual timing check; run with --ignored --nocapture when touching conversion speed"]
    fn bt709_bgra_to_i420_1080p_timing() {
        let width = 1920usize;
        let height = 1080usize;
        let mut src = vec![0u8; width * height * 4];
        for (i, pixel) in src.chunks_exact_mut(4).enumerate() {
            pixel[0] = (i & 0xff) as u8;
            pixel[1] = ((i >> 8) & 0xff) as u8;
            pixel[2] = ((i >> 16) & 0xff) as u8;
            pixel[3] = 255;
        }
        let mut y = vec![0u8; width * height];
        let mut u = vec![0u8; (width / 2) * (height / 2)];
        let mut v = vec![0u8; (width / 2) * (height / 2)];

        let start = std::time::Instant::now();
        assert!(convert_apple_bgra_to_i420(
            &src,
            width * 4,
            &mut y,
            width as u32,
            &mut u,
            (width / 2) as u32,
            &mut v,
            (width / 2) as u32,
            width as u32,
            height as u32,
            VideoColorProfile::SRGB_BT709_FULL,
        ));
        let elapsed = start.elapsed();
        println!(
            "BT.709 full-range BGRA->I420 1920x1080 conversion took {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }
}

/// Whether the sender's actual live RTP encodings (by RID) cover every RID
/// a quality-only live-parameter update targets. The selected ladder owns
/// the target shape: legacy and raised use q/h/f, while two-rung variants use q/h.
/// Applying an update by a missing RID would silently no-op a cap or
/// misdirect it, so this check remains fail-closed.
fn live_encoding_shape_covers_updates(
    live_rids: &std::collections::HashSet<String>,
    updates: &[livekit::prelude::PublishingLayerParameters],
) -> bool {
    updates.iter().all(|update| live_rids.contains(&update.rid))
}

/// How one push counts toward the publish-drop streak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushStreakOutcome {
    Published,
    Failed,
    SkippedDegenerate,
}

/// Why a push did not reach the source. Carried per push, so a skip can
/// never be confused with a failure on another push of the same track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushMiss {
    /// Conversion, geometry or capture failure: a dropped push.
    Failed,
    /// Below the publish floor, skipped on purpose (PETAL-DESKTOP-4Y).
    SkippedDegenerate,
}

/// The push chain's internal result; the public entry points expose `.ok()`.
type PushResult = Result<PublishedFrameTiming, PushMiss>;

fn push_streak_outcome(result: PushResult) -> PushStreakOutcome {
    match result {
        Ok(_) => PushStreakOutcome::Published,
        Err(PushMiss::Failed) => PushStreakOutcome::Failed,
        Err(PushMiss::SkippedDegenerate) => PushStreakOutcome::SkippedDegenerate,
    }
}

/// Core of `PublishedTrack::record_push_outcome`, extracted so a #866-shaped
/// storm (a long run of consecutive failed/mismatched pushes) is
/// unit-testable without a live `PublishedTrack` -- it holds an `Arc<Room>`
/// and a `NativeVideoSource` and cannot be built offline (see the
/// `RecoveryHarness` doc comment below). Returns the diagnostic to capture,
/// if the drop streak just tripped.
fn push_drop_streak_diagnostic(
    detector: &Mutex<crate::logging::DropStreakDetector>,
    track_name: &str,
    outcome: PushStreakOutcome,
    now: std::time::Instant,
) -> Option<crate::logging::SentryDiagnosticEvent> {
    let published = match outcome {
        PushStreakOutcome::Published => true,
        PushStreakOutcome::Failed => false,
        // A deliberate degenerate-frame skip is neither: it must not trip
        // publish-drop-streak, nor reset a real streak (PETAL-DESKTOP-4Y).
        PushStreakOutcome::SkippedDegenerate => return None,
    };
    let mut guard = detector.lock_unpoisoned();
    let tripped = guard.record(published, now);
    drop(guard);
    if !tripped {
        return None;
    }
    let scope = if track_name.starts_with(CAMERA_TRACK_PREFIX) {
        crate::logging::StormScopeTag::Camera
    } else {
        crate::logging::StormScopeTag::WindowShare
    };
    Some(crate::logging::SentryDiagnosticEvent::PublishDropStreak(
        crate::logging::StormDiagnostic {
            role: crate::logging::DiagnosticRole::Sharer,
            scope,
        },
    ))
}

impl PublishedTrack {
    pub fn room(&self) -> Arc<Room> {
        self.room.clone()
    }

    pub fn quality(&self) -> ShareQuality {
        *self
            .quality
            .lock()
            .expect("published track quality mutex poisoned")
    }

    /// The cadence this share actually publishes at, already capped to its
    /// geometry's H.264 Level 5.2 ceiling. The session's push gate is derived
    /// from this rather than from a second, independent figure.
    pub fn cadence_fps(&self) -> u32 {
        self.cadence_fps.load(Ordering::Relaxed)
    }

    /// Windows: re-cap this share's cadence for a NEW published geometry.
    /// Called from `push_bgra`'s re-anchor before the first new-size frame is
    /// pushed, so the encoder reconfigures for that frame with a cadence the
    /// geometry affords (a 60 fps share that grows past 4K drops to 30 and
    /// stays inside H.264 Level 5.2). The cadence only ratchets down: the
    /// current cadence capped again, never the original choice.
    ///
    /// No republish. If the update fails, the per-frame push gate in the
    /// session pump still holds the push to the new geometry's ceiling, and
    /// the failure is logged once for this share.
    #[cfg(target_os = "windows")]
    fn reapply_parameters_for_new_geometry(&self, width: u32, height: u32) {
        let previous = self.cadence_fps();
        let cadence = capped_share_cadence(previous, width, height);
        let updates = reapplied_layer_parameters(self.track.publishing_layer_parameters(), cadence);
        let applied = if updates.is_empty() {
            Err(RoomError::Internal(
                "the sender reported no encoding with a bitrate to update".to_string(),
            ))
        } else {
            self.track.set_publishing_layer_parameters(&updates)
        };
        match applied {
            Ok(()) => {
                self.cadence_fps.store(cadence, Ordering::Relaxed);
                if cadence != previous {
                    log::info!(
                        "publisher: re-anchor cadence {previous} -> {cadence} fps at {width}x{height} for track '{}' (the geometry's Level 5.2 ceiling; it does not rise again)",
                        self.track.name()
                    );
                }
            }
            Err(error) => {
                if !self.geometry_reapply_warned.swap(true, Ordering::Relaxed) {
                    log::warn!(
                        "publisher: could not re-apply the {cadence} fps cadence for '{}' at {width}x{height} (was {previous} fps): {error}; the push gate still caps the push to this geometry",
                        self.track.name()
                    );
                }
            }
        }
    }

    /// Apply a quality-tier change to the existing sender. The simulcast
    /// layout is fixed at publish time, so focus/dynacast flips only update
    /// live RTP encoding limits and retain the track SID.
    ///
    /// `layer_parameters` follows the shape resolved at publication: legacy
    /// and raised use q/h/f, while two-rung variants use q/h with their top on h. Verify
    /// the sender's actual live encodings cover every target before touching
    /// anything; otherwise fail closed so the caller can republish instead of
    /// applying a partial or wrong-layer update.
    pub async fn set_quality(&self, quality: ShareQuality) -> Result<(), RoomConnectionError> {
        if self.quality() == quality {
            return Ok(());
        }
        let updates = quality.layer_parameters(self.width(), self.height(), self.simulcast_ladder);
        let live_rids: std::collections::HashSet<String> = self
            .track
            .publishing_layer_parameters()
            .into_iter()
            .map(|layer| layer.rid)
            .collect();
        if !live_encoding_shape_covers_updates(&live_rids, &updates) {
            return Err(RoomConnectionError::Connect(RoomError::Internal(format!(
                "live sender encoding shape ({live_rids:?}) does not cover the {} ladder's expected update RIDs {:?} for track '{}' -- needs republish, not a live update",
                self.simulcast_ladder.as_str(),
                updates.iter().map(|update| update.rid.as_str()).collect::<Vec<_>>(),
                self.track.name()
            ))));
        }
        self.track
            .set_publishing_layer_parameters(&updates)
            .map_err(RoomConnectionError::Connect)?;
        // The tier's cadence is part of what a quality switch changes, and the
        // session's push gate is derived from this field, so it has to follow
        // the switch or the gate and the encoder would disagree.
        self.cadence_fps.store(
            effective_share_cadence(quality, self.width(), self.height()).round() as u32,
            Ordering::Relaxed,
        );
        *self
            .quality
            .lock()
            .expect("published track quality mutex poisoned") = quality;
        log::info!(
            "publisher: updated live sender parameters for track '{}' to {:?} ({:.0}fps)",
            self.track.name(),
            quality,
            quality.capture_fps()
        );
        Ok(())
    }

    pub fn width(&self) -> u32 {
        self.published_width
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn height(&self) -> u32 {
        self.published_height
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn published_size(&self) -> (u32, u32) {
        (self.width(), self.height())
    }

    pub fn track(&self) -> LocalVideoTrack {
        self.track.clone()
    }

    /// This track's `TrackSid`, needed to unpublish it later via
    /// `LocalParticipant::unpublish_track`.
    pub fn sid(&self) -> TrackSid {
        self.track.sid()
    }

    /// Sample the capture -> WebRTC source boundary. The periodic encoder stats
    /// show what came out; this line shows whether frames arrived there
    /// accepted, how old they were, and whether conversion or the source call
    /// itself stalled. Sampling keeps a healthy 30 FPS stream quiet; unusually
    /// old or slow frames are always logged.
    ///
    /// Observational only: it never changes what is pushed, converted or
    /// published.
    fn log_source_boundary(&self, timing: PublishedFrameTiming) {
        let now = std::time::Instant::now();
        let slow_or_queued = timing.capture_age_ms >= 100.0
            || timing.convert_ms >= 10.0
            || timing.capture_frame_return_ms >= 5.0;
        let should_log = {
            let mut last = self
                .last_source_boundary_log
                .lock()
                .expect("source boundary log mutex poisoned");
            let periodic = last.is_none_or(|previous| {
                now.duration_since(previous) >= std::time::Duration::from_secs(5)
            });
            let slow_sample = slow_or_queued
                && last.is_none_or(|previous| {
                    now.duration_since(previous) >= std::time::Duration::from_secs(5)
                });
            if periodic || slow_sample {
                *last = Some(now);
                true
            } else {
                false
            }
        };
        if !should_log {
            return;
        }
        log::debug!(
            "[DEBUG-MEDIA-FPS] publisher: source boundary track='{}' frame_id={} accepted={} age_ms={:.1} convert_ms={:.1} capture_frame_return_ms={:.1}",
            self.track.name(),
            timing.frame_id,
            timing.source_accepted,
            timing.capture_age_ms,
            timing.convert_ms,
            timing.capture_frame_return_ms,
        );
    }

    /// One place where a push outcome updates the drop-streak detector. A window
    /// share and a camera reach it from different entry points; the scope tag comes
    /// from the track name so the Sentry event says which one stopped (#788).
    fn record_push_outcome(&self, outcome: PushResult) {
        note_frame_pushed(&self.frames_pushed, outcome.ok());
        if let Some(event) = push_drop_streak_diagnostic(
            &self.push_drop_streak,
            &self.track.name(),
            push_streak_outcome(outcome),
            std::time::Instant::now(),
        ) {
            crate::logging::capture_sentry_diagnostic(event);
        }
    }

    /// Republish this track's already-created `LocalVideoTrack` onto its
    /// room's local participant, rebuilding publish options from this
    /// track's published size and frame rate (#713 camera reconnect repair).
    /// Confirmed in
    /// the vendored SDK (`vendor/livekit/src/room/mod.rs`'s
    /// `handle_restarted`) that a full reconnect's own republish attempt
    /// UNPUBLISHES before it tries to republish -- so when that attempt
    /// times out, this participant is left with no publication at all, not a
    /// stale one; a plain `publish_track` call is correct here, no
    /// `unpublish` first. Only used for the camera: it has no quality ladder
    /// to reconcile (see `publish_camera`'s doc comment), unlike a window
    /// share, so this reuses the SAME `LocalVideoTrack`/`NativeVideoSource`
    /// rather than tearing down and recreating capture -- matching the
    /// SDK's own republish shape (same Track Arc, new server-assigned SID).
    pub(crate) async fn republish_camera_after_reconnect(&self) -> Result<(), RoomConnectionError> {
        let (width, height) = self.published_size();
        let mut publish_opts = camera_publish_options(width, height, self.published_frame_rate);
        let base_max_bitrate = publish_opts
            .video_encoding
            .as_ref()
            .map(|encoding| encoding.max_bitrate)
            .unwrap_or(CAMERA_MAX_BITRATE_BPS);
        let share_live_initial = self
            .camera_share_coexistence
            .apply_to_publish_options(&mut publish_opts, base_max_bitrate);
        let startup_floor_bps = if share_live_initial.is_some() {
            None
        } else {
            publish_opts.min_bitrate
        };
        self.room
            .local_participant()
            .publish_track(LocalTrack::Video(self.track.clone()), publish_opts)
            .await?;
        log::info!(
            "publisher: camera track '{}' republished after reconnect publication repair",
            self.track.name()
        );
        if let Some((active_shares, bounds)) = share_live_initial {
            log_camera_share_live_engaged(
                &self.track.name(),
                active_shares,
                base_max_bitrate,
                bounds,
                true,
            );
        }
        let camera_id = match &self.coexistence_role {
            TrackCoexistenceRole::Camera { id, .. } => Some(*id),
            TrackCoexistenceRole::WindowShare { .. } => None,
        };
        let (startup_floor_cancel, coexistence_guard) = match camera_id {
            Some(camera_id) => {
                let cancel = self
                    .camera_share_coexistence
                    .reconcile_camera_after_publish(
                        camera_id,
                        self.track.clone(),
                        base_max_bitrate,
                        share_live_initial.is_some(),
                        startup_floor_bps.map(|bps| (bps, self.background_cancel.clone())),
                    );
                (
                    cancel,
                    Some((self.camera_share_coexistence.clone(), camera_id)),
                )
            }
            None => (
                startup_floor_bps.is_some().then(|| self.background_cancel.clone()),
                None,
            ),
        };
        // The republish builds a new sender with a new floor; without its own
        // release it stays pinned for the rest of the call (#275). Clearing an
        // already-clear floor is a no-op, so overlapping the original task is
        // harmless.
        if let (Some(floor_bps), Some(cancel)) = (startup_floor_bps, startup_floor_cancel) {
            let track_for_floor = self.track.clone();
            tokio::spawn(async move {
                release_startup_min_bitrate(track_for_floor, floor_bps, cancel, coexistence_guard)
                    .await;
            });
        }
        Ok(())
    }

    /// #411: tear this camera's sender down and publish the SAME
    /// `LocalVideoTrack` again, which builds a new sender, a new libwebrtc
    /// `VideoStreamEncoder` and a new `VTCompressionSession`. This is the one
    /// lever Petal has over a wedged VideoToolbox session: libwebrtc only
    /// resets one itself for a synchronous `kVTInvalidSessionErr` /
    /// `kVTVideoEncoderMalfunctionErr`, never for the asynchronous callback
    /// failures #411 logged for 37 minutes. Same shape as the SDK's own
    /// `handle_restarted` republish (unpublish, then publish the same track)
    /// and as [`Self::republish_camera_after_reconnect`]. Unlike
    /// [`Self::unpublish`] it leaves `background_cancel` alone: the track's
    /// diagnostics and its encoder-health monitor outlive the re-creation.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) async fn recreate_camera_encoder(&self) -> Result<(), RoomConnectionError> {
        let sid = self.sid();
        if let Err(error) = self.room.local_participant().unpublish_track(&sid).await {
            // Already gone (a reconnect raced us): publishing below is still
            // the right repair.
            log::warn!(
                "publisher: camera encoder re-create: unpublish of the wedged sender failed ({error}); publishing anyway"
            );
        }
        self.republish_camera_after_reconnect().await?;
        log::info!(
            "publisher: camera track '{}' re-created its encoder (#411)",
            self.track.name()
        );
        Ok(())
    }

    /// #411: this track's encoded-frame total, summed over its video
    /// `outbound-rtp` entries. `None` when stats cannot be read or carry no
    /// video entry (between an unpublish and the next publish).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) async fn frames_encoded(&self) -> Option<u64> {
        let stats = self.track.get_stats().await.ok()?;
        let mut total = None;
        for stat in stats {
            let livekit::webrtc::stats::RtcStats::OutboundRtp(outbound) = stat else {
                continue;
            };
            if outbound.stream.kind != "video" {
                continue;
            }
            total = Some(total.unwrap_or(0u64) + u64::from(outbound.outbound.frames_encoded));
        }
        total
    }

    /// Cancelled when this track is terminally unpublished ([`Self::unpublish`]).
    /// Background tasks bound to the publication's lifetime observe it.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn lifecycle_token(&self) -> CancellationToken {
        self.background_cancel.clone()
    }

    /// Unpublish this track from its room. Does NOT close/disconnect the
    /// room itself -- callers with multiple tracks published on one room
    /// (SPEC.md §4.3 multi-window sharing) decide separately whether the
    /// room connection should be torn down (see `session.rs`).
    ///
    /// Quality changes use `PublishedTrack::set_quality`, which updates the
    /// existing sender's encoding limits in place. Dimension changes do NOT
    /// republish on Windows — frames are letterboxed to a fixed published
    /// size during a resize and the published size is re-anchored once the
    /// window settles (~2s; see `push_bgra`). Only the macOS session still
    /// republishes on a stable resize (its VideoToolbox encoder lifecycle
    /// tolerates re-creation; the MF/NVENC path on Windows must not).
    fn release_coexistence(&self) {
        match &self.coexistence_role {
            TrackCoexistenceRole::WindowShare { released } => {
                if !released.swap(true, Ordering::AcqRel) {
                    self.camera_share_coexistence.on_window_share_stopped();
                }
            }
            TrackCoexistenceRole::Camera { id, released } => {
                if !released.swap(true, Ordering::AcqRel) {
                    self.camera_share_coexistence.unregister_camera(*id);
                }
            }
        }
    }

    pub async fn unpublish(&self) -> Result<(), RoomConnectionError> {
        // Diagnostics are local to this publication. Stop them before the
        // network tail so a failed/delayed unpublish cannot leave a poller
        // querying a dead sender.
        self.background_cancel.cancel();
        self.release_coexistence();
        // Debug/test-only fault injection for the real hover-tab toggle path.
        // This lets the cockpit hold or fail the network tail after the local
        // capture/border boundary without changing release behavior (#420).
        #[cfg(any(test, debug_assertions))]
        {
            if let Ok(delay_ms) = std::env::var("PETAL_TEST_UNPUBLISH_DELAY_MS") {
                if let Ok(delay_ms) = delay_ms.parse::<u64>() {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
            }
            if std::env::var("PETAL_TEST_UNPUBLISH_FAIL").is_ok() {
                return Err(RoomConnectionError::InvalidVideoConfig(
                    "injected unpublish failure".to_string(),
                ));
            }
        }
        self.room
            .local_participant()
            .unpublish_track(&self.sid())
            .await?;
        Ok(())
    }

    pub fn disable_native_zero_copy(&self, reason: &str) {
        if self
            .native_zero_copy_latch
            .lock_unpoisoned()
            .disable_without_timing(std::time::Instant::now())
        {
            log::warn!(
                "publisher: disabling native CVPixelBuffer publish path for track '{}' ({reason}; no native frame timing available); future frames will use NV12->I420 fallback for {:.1}s before re-probing",
                self.track.name(),
                NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF.as_secs_f64(),
            );
        }
    }

    fn disable_native_zero_copy_after_capture_failure(
        &self,
        reason: &str,
        capture_frame_elapsed: std::time::Duration,
    ) {
        let transition = self
            .native_zero_copy_latch
            .lock_unpoisoned()
            .record_native_capture_failure(std::time::Instant::now());
        let capture_frame_return_ms = capture_frame_elapsed.as_secs_f64() * 1000.0;
        match transition {
            NativeZeroCopyTransition::Disabled { fallback_for } => log::warn!(
                "publisher: disabling native CVPixelBuffer publish path for track '{}' ({reason}; native capture_frame took {:.1}ms); future frames will use NV12->I420 fallback for {:.1}s before re-probing",
                self.track.name(),
                capture_frame_return_ms,
                fallback_for.as_secs_f64(),
            ),
            NativeZeroCopyTransition::ReprobeStillSlow { fallback_for } => log::warn!(
                "publisher: native zero-copy re-probe failed after {capture_frame_return_ms:.1}ms ({reason}); keeping NV12->I420 fallback for {:.1}s before the next re-probe",
                fallback_for.as_secs_f64(),
            ),
            NativeZeroCopyTransition::None | NativeZeroCopyTransition::Reenabled => {
                unreachable!("native capture failures never leave zero-copy enabled")
            }
        }
    }

    fn record_native_capture_transition(&self, capture_frame_elapsed: std::time::Duration) {
        let transition = self
            .native_zero_copy_latch
            .lock_unpoisoned()
            .record_native_capture(std::time::Instant::now(), capture_frame_elapsed);
        let capture_frame_return_ms = capture_frame_elapsed.as_secs_f64() * 1000.0;
        match transition {
            NativeZeroCopyTransition::None => {}
            NativeZeroCopyTransition::Disabled { fallback_for } => log::warn!(
                "publisher: native capture_frame took {capture_frame_return_ms:.1}ms (> {NATIVE_CAPTURE_FRAME_STALL_THRESHOLD_MS:.1}ms) on {NATIVE_ZERO_COPY_SLOW_FRAME_STRIKES} slow frames within {:.1}s; future frames will use NV12->I420 fallback for {:.1}s before re-probing",
                NATIVE_ZERO_COPY_SLOW_FRAME_WINDOW.as_secs_f64(),
                fallback_for.as_secs_f64(),
            ),
            NativeZeroCopyTransition::ReprobeStillSlow { fallback_for } => log::warn!(
                "publisher: native zero-copy re-probe took {capture_frame_return_ms:.1}ms (> {NATIVE_CAPTURE_FRAME_STALL_THRESHOLD_MS:.1}ms); keeping NV12->I420 fallback for {:.1}s before the next re-probe",
                fallback_for.as_secs_f64(),
            ),
            NativeZeroCopyTransition::Reenabled => log::warn!(
                "publisher: re-enabling native CVPixelBuffer publish path for track '{}' after zero-copy re-probe completed in {capture_frame_return_ms:.1}ms",
                self.track.name(),
            ),
        }
    }

    /// The single entry into `rtc_source.capture_frame` (#506): waits out
    /// [`SOURCE_PUSH_MIN_SPACING`] since the previous push first. `started` is
    /// reset after the wait so `capture_frame_return_ms` (and the zero-copy
    /// stall latch fed by it) never counts the wait.
    ///
    /// `Err(SkippedDegenerate)` means the frame never reached the source: it
    /// propagates to the public entry points as `None`, so the pump's retry
    /// loop, pushed counters and first-frame stage never count it, and the
    /// drop streak treats it as neutral. `Ok(false)` is a real limiter
    /// rejection and stays retryable.
    fn capture_to_source<T: AsRef<dyn VideoBuffer>>(
        &self,
        frame: &VideoFrame<T>,
        started: &mut std::time::Instant,
    ) -> Result<bool, PushMiss> {
        // PETAL-DESKTOP-4Y: skip, never push, a frame libwebrtc may size to 0
        // (process abort). The receiver holds its last frame; nothing unpublishes.
        let (frame_width, frame_height) = {
            let buffer = frame.buffer.as_ref();
            (buffer.width(), buffer.height())
        };
        if frame_below_publishable_edge(frame_width, frame_height, self.min_publish_edge) {
            self.note_degenerate_frame_skipped(
                frame_width,
                frame_height,
                degenerate_axis(frame_width, frame_height, self.min_publish_edge),
            );
            return Err(PushMiss::SkippedDegenerate);
        }
        let mut spacer = self.source_push_spacer.lock_unpoisoned();
        let wait = spacer.wait_before_push(std::time::Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        *started = std::time::Instant::now();
        let captured = capture_frame_counting_source_drops(&self.rtc_source, frame);
        spacer.record_return(std::time::Instant::now());
        drop(spacer);
        // #534: the webrtc-sys guard dropped it (Patch 8/9). Same outcome as
        // the floor skip above: not published, and the diagnostic fires.
        captured.map_err(|axis| {
            self.note_degenerate_frame_skipped(frame_width, frame_height, axis);
            PushMiss::SkippedDegenerate
        })
    }

    fn note_degenerate_frame_skipped(
        &self,
        frame_width: u32,
        frame_height: u32,
        axis: crate::logging::DegenerateAxisTag,
    ) {
        let now = std::time::Instant::now();
        // Own slot for source drops, so a floor-skip storm cannot hide them.
        let slot = if axis == crate::logging::DegenerateAxisTag::Adapter {
            &self.last_source_degenerate_drop_log
        } else {
            &self.last_degenerate_skip_log
        };
        let should_log = {
            let mut last = slot.lock_unpoisoned();
            let due = last.is_none_or(|previous| {
                now.duration_since(previous) >= DEGENERATE_SKIP_LOG_INTERVAL
            });
            if due {
                *last = Some(now);
            }
            due
        };
        if !should_log {
            return;
        }
        let (published_width, published_height) = self.published_size();
        let track_name = self.track.name();
        let diagnostic = degenerate_frame_diagnostic(
            (frame_width, frame_height),
            (published_width, published_height),
            axis,
        );
        // WARN and INFO become Sentry breadcrumbs: closed buckets only there.
        // Raw sizes and the (identity-bearing) track name stay at DEBUG.
        log::warn!("{}", degenerate_skip_warning(&track_name, diagnostic));
        log::debug!(
            "publisher: degenerate frame detail track='{track_name}' frame={frame_width}x{frame_height} published={published_width}x{published_height} min_edge={}",
            self.min_publish_edge,
        );
        crate::logging::capture_sentry_diagnostic(
            crate::logging::SentryDiagnosticEvent::DegenerateFrameSkipped(diagnostic),
        );
    }

    /// Convert a captured frame to I420 and push it into the LiveKit
    /// video source, stamping SPEC.md §7's embedded measurement metadata
    /// (capture wall-clock timestamp + monotonic frame id) via LiveKit's
    /// built-in frame metadata trailer.
    ///
    /// Sender-side size constancy (#714): a captured frame whose size
    /// doesn't match the published size (an in-progress window resize, on
    /// EITHER platform) is never silently dropped and never pushed at its
    /// raw mismatched size either -- both conversion paths letterbox-scale
    /// it to the published size before pushing, so a resize never produces
    /// a multi-second gap with nothing reaching the receiver:
    /// - `push_bgra` (Windows): letterboxes AND re-anchors the published
    ///   size once the window settles (~2s) -- Windows removed track
    ///   republish-on-resize entirely (fcbfa4f4), so the push-level
    ///   reanchor is the ONLY mechanism that ever changes the encoded size.
    /// - `push_nv12_with_convert_started` (macOS window shares + the NV12
    ///   camera fallback): letterboxes to the CURRENT published size but
    ///   never reanchors it itself -- macOS's session pump
    ///   (`session::share::ResizeDebounce`) still owns the republish
    ///   decision (its own debounce, `RESIZE_REPUBLISH_STABLE_FRAMES`) and
    ///   is the only thing that changes `self.width()`/`self.height()`, via
    ///   a full unpublish/republish once the resize settles. Duplicating a
    ///   second, independent reanchor clock at this layer (Windows' scheme)
    ///   would race the session's own debounce -- whichever one flips the
    ///   published size first would silently mask the other, and the
    ///   session's republish is still required on macOS to keep the
    ///   simulcast ladder correct for the settled resolution, not just the
    ///   encoded pixels.
    pub fn push_frame(
        &self,
        captured: &CapturedFrame,
        capture_wall_time_us: u64,
    ) -> Option<PublishedFrameTiming> {
        // #391 red proof: a debug-only, env-gated sender freeze. No-op unless
        // PETAL_TEST_SHARE_PAUSE is set; never compiled into a release.
        #[cfg(debug_assertions)]
        if super::test_share_pause::should_drop(&self.track.name()) {
            return None;
        }
        let result = self.push_frame_inner(captured, capture_wall_time_us);
        if let Ok(timing) = result {
            self.log_source_boundary(timing);
        }
        self.record_push_outcome(result);
        result.ok()
    }

    fn push_frame_inner(
        &self,
        captured: &CapturedFrame,
        capture_wall_time_us: u64,
    ) -> PushResult {
        match &captured.payload {
            CapturedFramePayload::Native { pixel_buffer } => {
                // The zero-copy CVPixelBuffer path hands the buffer straight
                // to webrtc with no conversion step -- there is no I420
                // buffer here to letterbox into (doing so would require an
                // IOSurface-level scale/copy, defeating the entire point of
                // "zero-copy"). While the captured size doesn't match the
                // published size (an in-progress resize), skip the
                // zero-copy attempt and fall through to
                // `push_native_fallback`, which converts to NV12 -> I420
                // and CAN letterbox (see `push_nv12_with_convert_started`).
                let (published_width, published_height) = self.published_size();
                let size_matches_published =
                    captured.width == published_width && captured.height == published_height;
                let native_attempt_due = size_matches_published
                    && !self.native_publish_disabled_by_env
                    && self
                        .native_zero_copy_latch
                        .lock_unpoisoned()
                        .native_attempt_due(std::time::Instant::now());
                if native_attempt_due {
                    match self.push_native(pixel_buffer, capture_wall_time_us) {
                        Ok(None) => return Err(PushMiss::SkippedDegenerate),
                        Ok(Some(timing)) => {
                            self.record_native_capture_transition(
                                std::time::Duration::from_secs_f64(
                                    timing.capture_frame_return_ms / 1000.0,
                                ),
                            );
                            return Ok(timing);
                        }
                        Err(failure) => {
                            self.disable_native_zero_copy_after_capture_failure(
                                failure.reason,
                                failure.capture_frame_elapsed,
                            );
                        }
                    }
                }
                self.push_native_fallback(
                    pixel_buffer,
                    captured.width,
                    captured.height,
                    captured.color_profile,
                    capture_wall_time_us,
                )
            }
            payload => self.push_copied_payload(
                payload,
                captured.width,
                captured.height,
                captured.color_profile,
                capture_wall_time_us,
                std::time::Instant::now(),
            ),
        }
    }

    #[cfg(target_os = "macos")]
    fn push_native(
        &self,
        pixel_buffer: &crate::capture::NativeCapturedPixelBuffer,
        capture_wall_time_us: u64,
    ) -> Result<Option<PublishedFrameTiming>, NativeCaptureFailure> {
        let frame_id = self
            .frame_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut capture_frame_started = std::time::Instant::now();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            // #179: LiveKit's ObjC bridge consumes/releases the CVPixelBufferRef.
            // Hand it a fresh retain, never the frame's owned reference.
            let retained_ptr = unsafe { pixel_buffer.retained_ptr_for_consuming_native_buffer() };
            let native_buffer = unsafe { NativeBuffer::from_cv_pixel_buffer(retained_ptr) };
            let frame = VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: 0,
                frame_metadata: Some(FrameMetadata {
                    user_timestamp: Some(capture_wall_time_us),
                    frame_id: Some(frame_id),
                }),
                buffer: &native_buffer,
            };
            self.capture_to_source(&frame, &mut capture_frame_started)
        }));
        let capture_frame_return_ms = capture_frame_started.elapsed().as_secs_f64() * 1000.0;
        let Ok(source_accepted) = result else {
            return Err(NativeCaptureFailure {
                reason: "native capture_frame panicked",
                capture_frame_elapsed: capture_frame_started.elapsed(),
            });
        };
        // `Err(SkippedDegenerate)`: never reached the source. Not a native
        // failure, so the zero-copy latch is left alone.
        let Ok(source_accepted) = source_accepted else {
            return Ok(None);
        };
        Ok(Some(PublishedFrameTiming {
            convert_ms: 0.0,
            capture_frame_return_ms,
            capture_age_ms: capture_age_ms(capture_wall_time_us),
            frame_id,
            source_accepted,
        }))
    }

    #[cfg(not(target_os = "macos"))]
    fn push_native(
        &self,
        _pixel_buffer: &crate::capture::NativeCapturedPixelBuffer,
        _capture_wall_time_us: u64,
    ) -> Result<Option<PublishedFrameTiming>, NativeCaptureFailure> {
        Err(NativeCaptureFailure {
            reason: "native capture buffers are not implemented for this platform",
            capture_frame_elapsed: std::time::Duration::ZERO,
        })
    }

    fn push_native_fallback(
        &self,
        pixel_buffer: &crate::capture::NativeCapturedPixelBuffer,
        width: u32,
        height: u32,
        color_profile: VideoColorProfile,
        capture_wall_time_us: u64,
    ) -> PushResult {
        let convert_started = std::time::Instant::now();
        let payload =
            match pixel_buffer.copy_nv12_payload_with_pool(Some(&self.native_fallback_pool)) {
                Ok(payload) => payload,
                Err(e) => {
                    log::warn!("publisher: native fallback could not copy NV12 payload: {e}");
                    return Err(PushMiss::Failed);
                }
            };
        self.push_copied_payload(
            &payload,
            width,
            height,
            color_profile,
            capture_wall_time_us,
            convert_started,
        )
    }

    fn push_copied_payload(
        &self,
        payload: &CapturedFramePayload,
        width: u32,
        height: u32,
        color_profile: VideoColorProfile,
        capture_wall_time_us: u64,
        convert_started: std::time::Instant,
    ) -> PushResult {
        match payload {
            CapturedFramePayload::Nv12 {
                y,
                y_stride,
                uv,
                uv_stride,
            } => self.push_nv12_with_convert_started(
                y,
                *y_stride,
                uv,
                *uv_stride,
                width,
                height,
                capture_wall_time_us,
                convert_started,
            ),
            CapturedFramePayload::Bgra {
                data,
                bytes_per_row,
            } => self.push_bgra(
                data,
                *bytes_per_row,
                width,
                height,
                color_profile,
                capture_wall_time_us,
                convert_started,
            ),
            CapturedFramePayload::Native { pixel_buffer } => self.push_native_fallback(
                pixel_buffer,
                width,
                height,
                color_profile,
                capture_wall_time_us,
            ),
        }
    }

    fn push_bgra(
        &self,
        data: &[u8],
        bytes_per_row: usize,
        width: u32,
        height: u32,
        color_profile: VideoColorProfile,
        capture_wall_time_us: u64,
        convert_started: std::time::Instant,
    ) -> PushResult {
        let mut i420_pool = self.i420_pool.lock_unpoisoned();
        let i420 = i420_pool.buffer(width, height);
        let (stride_y, stride_u, stride_v) = i420.strides();

        // convert_apple_bgra_to_i420 enforces the copied payload's exact
        // bytes-per-row extent before any raw-pointer libyuv dispatch (#500).
        // libyuv-"ARGB" == Apple-BGRA byte order; rs_BGRAToI420 was the
        // blue-tint bug (see module doc / issue #24).
        let (data_y, data_u, data_v) = i420.data_mut();
        if !convert_apple_bgra_to_i420(
            data,
            bytes_per_row,
            data_y,
            stride_y,
            data_u,
            stride_u,
            data_v,
            stride_v,
            width,
            height,
            published_window_color_profile(color_profile),
        ) {
            return Err(PushMiss::Failed);
        }
        let convert_ms = convert_started.elapsed().as_secs_f64() * 1000.0;

        let frame_id = self
            .frame_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // Sender-side size constancy: letterbox-scale the captured frame to
        // the published size so the ENCODED size stays constant. webrtc
        // re-creates the encoder on ANY frame-size change and that churn
        // breaks the NVIDIA MF encoder after a few generations (proven
        // cross-machine 2026-08-05: MF hardware -> OpenH264 fallback -> 0
        // RTP -> receiver freeze). When the window SETTLES (~2s at one
        // size), re-anchor the published size to it: the next frame then
        // flows at the new size -> exactly ONE encoder recreation per
        // gesture. The receiver crops the interim letterbox bars.
        let (published_width, published_height) = self.published_size();
        if width != published_width || height != published_height {
            let now = std::time::Instant::now();
            let should_reanchor = {
                let mut settle = self
                    .resize_settle
                    .lock()
                    .expect("published track resize settle mutex poisoned");
                Self::settle_decides_reanchor(
                    &mut settle,
                    (width, height),
                    now,
                    REANCHOR_SETTLE_DWELL,
                )
            };
            if should_reanchor {
                #[cfg(target_os = "windows")]
                self.reapply_parameters_for_new_geometry(width, height);
                self.published_width
                    .store(width, std::sync::atomic::Ordering::Relaxed);
                self.published_height
                    .store(height, std::sync::atomic::Ordering::Relaxed);
                log::info!(
                    "publisher: re-anchored '{}' published size to {width}x{height} (window settled; one encoder recreation)",
                    self.track.name()
                );
            }
        } else {
            *self
                .resize_settle
                .lock()
                .expect("published track resize settle mutex poisoned") = None;
        }
        let (published_width, published_height) = self.published_size();
        // Windows-only. `push_i420_letterboxed` and `push_native` (both macOS)
        // deliberately keep the pre-existing zero stamp so the two platforms
        // stay comparable.
        let frame_clock_us = share_frame_clock_us(capture_wall_time_us);
        let mut scaled;
        let frame = if width == published_width && height == published_height {
            VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: frame_clock_us,
                frame_metadata: Some(FrameMetadata {
                    user_timestamp: Some(capture_wall_time_us),
                    frame_id: Some(frame_id),
                }),
                buffer: &*i420,
            }
        } else {
            scaled = I420Buffer::new(published_width, published_height);
            if !Self::letterbox_scale_i420(
                &*i420,
                width,
                height,
                &mut scaled,
                published_width,
                published_height,
            ) {
                // Never-black-frame hard rule: `scaled` is a black-filled
                // canvas on failure. Drop this frame; the receiver holds the
                // last good one, and the next capture gets a fresh attempt.
                return Err(PushMiss::Failed);
            }
            VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: frame_clock_us,
                frame_metadata: Some(FrameMetadata {
                    user_timestamp: Some(capture_wall_time_us),
                    frame_id: Some(frame_id),
                }),
                buffer: &scaled,
            }
        };

        let mut capture_frame_started = std::time::Instant::now();
        let source_accepted = self.capture_to_source(&frame, &mut capture_frame_started)?;
        let capture_frame_return_ms = capture_frame_started.elapsed().as_secs_f64() * 1000.0;
        Ok(PublishedFrameTiming {
            convert_ms,
            capture_frame_return_ms,
            capture_age_ms: capture_age_ms(capture_wall_time_us),
            frame_id,
            source_accepted,
        })
    }

    /// Letterbox-scale an I420 frame to fit inside (dst_w x dst_h) preserving
    /// aspect ratio, padding with black bars (Y=16, U/V=128). Keeps the
    /// published/encoded size constant across window resizes so webrtc never
    /// re-creates the encoder (the resize-freeze root cause). The scaled
    /// region sits centered; libyuv I420Scale (bilinear) writes into the
    /// (sw x sh) sub-region of the black-padded destination.
    /// Returns `false` on an `I420Scale` failure -- `dst` is left black-filled
    /// in that case (never the scaled source), so the caller MUST drop the
    /// frame rather than push `dst`: this repo's hard rule is "never show a
    /// black frame," and a black-filled letterbox canvas is exactly that.
    fn letterbox_scale_i420(
        src: &I420Buffer,
        src_w: u32,
        src_h: u32,
        dst: &mut I420Buffer,
        dst_w: u32,
        dst_h: u32,
    ) -> bool {
        let fit = ((dst_w as f32) / (src_w as f32)).min((dst_h as f32) / (src_h as f32));
        let sw = ((src_w as f32) * fit).round().max(1.0) as i32;
        let sh = ((src_h as f32) * fit).round().max(1.0) as i32;
        let off_x = ((dst_w as i32 - sw) / 2).max(0) as usize;
        let off_y = ((dst_h as i32 - sh) / 2).max(0) as usize;

        let (src_y, src_u, src_v) = src.data();
        let (src_sy, src_su, src_sv) = src.strides();
        let (dst_sy, dst_su, dst_sv) = dst.strides();
        let (dst_y, dst_u, dst_v) = dst.data_mut();
        let dst_wu = dst_w as usize;
        let dst_hu = dst_h as usize;

        // Black fill (Y=16, U/V=128); the scaled region overwrites the center.
        // div_ceil: an odd dst leaves a last chroma row/column that must still
        // be filled (U=0/V=0 there would show as a green fringe).
        for row in 0..dst_hu {
            let base = row * dst_sy as usize;
            dst_y[base..base + dst_wu].fill(16);
        }
        let chroma_rows = (dst_hu + 1) / 2;
        let chroma_cols = (dst_wu + 1) / 2;
        for row in 0..chroma_rows {
            let u_base = row * dst_su as usize;
            dst_u[u_base..u_base + chroma_cols].fill(128);
            let v_base = row * dst_sv as usize;
            dst_v[v_base..v_base + chroma_cols].fill(128);
        }

        let dst_y_ptr = dst_y.as_mut_ptr();
        let dst_u_ptr = dst_u.as_mut_ptr();
        let dst_v_ptr = dst_v.as_mut_ptr();
        let scale_failed = unsafe {
            webrtc_sys::yuv_helper::ffi::i420_scale(
                src_y.as_ptr(),
                src_sy as i32,
                src_u.as_ptr(),
                src_su as i32,
                src_v.as_ptr(),
                src_sv as i32,
                src_w as i32,
                src_h as i32,
                // libyuv writes at the offset with the FULL stride, so the
                // letterbox borders around the region stay black.
                dst_y_ptr.add(off_y * dst_sy as usize + off_x),
                dst_sy as i32,
                dst_u_ptr.add((off_y / 2) * dst_su as usize + off_x / 2),
                dst_su as i32,
                dst_v_ptr.add((off_y / 2) * dst_sv as usize + off_x / 2),
                dst_sv as i32,
                sw,
                sh,
            )
            .is_err()
        };
        if scale_failed {
            // `dst` is left black-filled here -- the caller must NOT push it
            // (never-black-frame hard rule). Dropping this one frame is safe:
            // receivers hold the last good frame across a gap, and the next
            // captured frame gets a fresh attempt.
            log::warn!("letterbox_scale_i420: I420Scale failed; dropping this frame");
        }
        !scale_failed
    }

    /// Re-anchor state machine: returns true (and clears the state) when the
    /// captured size has been stable for `dwell`. CRITICAL: `first_seen` is
    /// only (re)started when the tracked size CHANGES — refreshing it every
    /// frame would make the dwell never elapse, so the published size would
    /// never re-anchor and the share would stay letterboxed forever.
    fn settle_decides_reanchor(
        settle: &mut Option<((u32, u32), std::time::Instant)>,
        size: (u32, u32),
        now: std::time::Instant,
        dwell: std::time::Duration,
    ) -> bool {
        match *settle {
            Some((tracked, first_seen)) if tracked == size => {
                if now.duration_since(first_seen) >= dwell {
                    *settle = None;
                    true
                } else {
                    false // keep first_seen; the dwell is still pending
                }
            }
            _ => {
                *settle = Some((size, now));
                false
            }
        }
    }

    /// Convert one NV12 (bi-planar Y + interleaved UV) frame to I420 and push
    /// it. `rs_NV12ToI420` is the correct libyuv call for U-first
    /// interleaving; `rs_NV21ToI420` would swap U/V (the NV analogue of the
    /// issue #24 naming trap -- pinned by a unit test below).
    ///
    /// PUBLIC-API note (#714): despite the doc comment this used to carry,
    /// this method's only real callers are the camera pumps
    /// (`crate::camera_session::start_camera_frame_pump` on both platforms) --
    /// grep `.push_nv12(` before assuming otherwise. Window shares do NOT go
    /// through here: `PublishedTrack::push_frame` dispatches NV12 window frames
    /// to `push_nv12_with_convert_started` directly (via `push_copied_payload`).
    ///
    /// A size mismatch is dropped only briefly (#866): a camera that restarted at
    /// a new resolution used to drop EVERY frame forever, freezing every peer.
    /// `resolve_camera_push_size` owns that decision -- keep this a thin
    /// dispatcher over it, since it is the tested unit.
    pub fn push_nv12(
        &self,
        y: &[u8],
        y_stride: u32,
        uv: &[u8],
        uv_stride: u32,
        width: u32,
        height: u32,
        capture_wall_time_us: u64,
    ) -> Option<PublishedFrameTiming> {
        let result = self.push_nv12_inner(
            y,
            y_stride,
            uv,
            uv_stride,
            width,
            height,
            capture_wall_time_us,
        );
        if let Ok(timing) = result {
            self.log_source_boundary(timing);
        }
        self.record_push_outcome(result);
        result.ok()
    }

    fn push_nv12_inner(
        &self,
        y: &[u8],
        y_stride: u32,
        uv: &[u8],
        uv_stride: u32,
        width: u32,
        height: u32,
        capture_wall_time_us: u64,
    ) -> PushResult {
        let decision = resolve_camera_push_size(
            &self.camera_size_recovery,
            &self.published_width,
            &self.published_height,
            (width, height),
            std::time::Instant::now(),
        );
        if let Some(event) = decision.diagnostic {
            crate::logging::capture_sentry_diagnostic(event);
        }
        if decision.verdict == CameraPushVerdict::Drop {
            return Err(PushMiss::Failed);
        }

        self.push_nv12_with_convert_started(
            y,
            y_stride,
            uv,
            uv_stride,
            width,
            height,
            capture_wall_time_us,
            std::time::Instant::now(),
        )
    }

    fn push_nv12_with_convert_started(
        &self,
        y: &[u8],
        y_stride: u32,
        uv: &[u8],
        uv_stride: u32,
        width: u32,
        height: u32,
        capture_wall_time_us: u64,
        convert_started: std::time::Instant,
    ) -> PushResult {
        let mut i420_pool = self.i420_pool.lock_unpoisoned();
        let i420 = i420_pool.buffer(width, height);
        let (stride_y, stride_u, stride_v) = i420.strides();
        let (data_y, data_u, data_v) = i420.data_mut();

        let mut nv12_scratch = self.nv12_scratch.lock_unpoisoned();
        if !convert_nv12_to_i420_with_scratch(
            &mut nv12_scratch,
            y,
            y_stride,
            uv,
            uv_stride,
            data_y,
            stride_y,
            data_u,
            stride_u,
            data_v,
            stride_v,
            width,
            height,
        ) {
            log::warn!("publisher: NV12->I420 conversion failed for {width}x{height}");
            return Err(PushMiss::Failed);
        }
        let convert_ms = convert_started.elapsed().as_secs_f64() * 1000.0;
        self.push_i420_letterboxed(&*i420, width, height, capture_wall_time_us, convert_ms)
    }

    /// Push an already-converted I420 frame, letterbox-scaling it to the
    /// PUBLISHED size (`self.width()`/`self.height()`) whenever `width`x
    /// `height` (the just-converted CAPTURED size) doesn't match it (#714).
    ///
    /// Deliberately does NOT reanchor the published size itself, unlike
    /// `push_bgra`'s Windows-only reanchor clock -- see `push_frame`'s doc
    /// comment for why a second independent reanchor here would race
    /// macOS's session-level resize debounce
    /// (`session::share::ResizeDebounce`), which remains the sole authority
    /// on when `self.width()`/`self.height()` actually change (a real
    /// unpublish/republish, needed to keep the simulcast ladder correct for
    /// the settled resolution). This function only guarantees that no
    /// resize, however long it takes to settle and republish, produces a
    /// gap with nothing reaching the receiver.
    fn push_i420_letterboxed(
        &self,
        i420: &I420Buffer,
        width: u32,
        height: u32,
        capture_wall_time_us: u64,
        convert_ms: f64,
    ) -> PushResult {
        let frame_id = self
            .frame_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (published_width, published_height) = self.published_size();
        let mut scaled;
        let frame = if width == published_width && height == published_height {
            VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: 0,
                frame_metadata: Some(FrameMetadata {
                    user_timestamp: Some(capture_wall_time_us),
                    frame_id: Some(frame_id),
                }),
                buffer: i420,
            }
        } else {
            scaled = I420Buffer::new(published_width, published_height);
            if !Self::letterbox_scale_i420(
                i420,
                width,
                height,
                &mut scaled,
                published_width,
                published_height,
            ) {
                // Never-black-frame hard rule: `scaled` is a black-filled
                // canvas on failure. Drop this frame; the receiver holds the
                // last good one, and the next capture gets a fresh attempt.
                return Err(PushMiss::Failed);
            }
            VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: 0,
                frame_metadata: Some(FrameMetadata {
                    user_timestamp: Some(capture_wall_time_us),
                    frame_id: Some(frame_id),
                }),
                buffer: &scaled,
            }
        };
        let mut capture_frame_started = std::time::Instant::now();
        let source_accepted = self.capture_to_source(&frame, &mut capture_frame_started)?;
        let capture_frame_return_ms = capture_frame_started.elapsed().as_secs_f64() * 1000.0;
        Ok(PublishedFrameTiming {
            convert_ms,
            capture_frame_return_ms,
            capture_age_ms: capture_age_ms(capture_wall_time_us),
            frame_id,
            source_accepted,
        })
    }
}

impl Drop for PublishedTrack {
    fn drop(&mut self) {
        // Idempotent fallback for any path that drops a publication without
        // going through `unpublish` (a failed connect, a replaced share, a
        // panic in the caller). Cancelling twice is a no-op.
        self.background_cancel.cancel();
        self.release_coexistence();
    }
}

async fn log_encoder_once(
    track: LocalVideoTrack,
    origin: EncoderPublishOrigin,
    recovery: Option<PostWakeEncoderFallbackRecovery>,
    cancel: CancellationToken,
) {
    let track_name = track.name().to_string();
    log_encoder_once_with(
        &track_name,
        || {
            let track = track.clone();
            let cancel = cancel.clone();
            async move {
                let stats = tokio::select! {
                    _ = cancel.cancelled() => return None,
                    result = track.get_stats() => result.ok()?,
                };
                let sender_parameters = track.publishing_layer_parameters();
                log::info!(
                    "publisher: sender encodings for '{}': {:?}; backend-specific GOP, frame-reordering, and rate-control properties are not exposed by pinned libwebrtc",
                    track.name(),
                    sender_parameters
                );
                stats.iter().find_map(|stat| {
                    let livekit::webrtc::stats::RtcStats::OutboundRtp(outbound) = stat else {
                        return None;
                    };
                    if outbound.stream.kind != "video"
                        || outbound.outbound.encoder_implementation.is_empty()
                    {
                        return None;
                    }
                    let h264_fmtp =
                        codec_fmtp_for_id(&stats, &outbound.stream.codec_id).unwrap_or_default();
                    let h264_profile = h264_profile_level_id_from_fmtp(&h264_fmtp)
                        .unwrap_or("unknown")
                        .to_string();
                    Some(EncoderObservation {
                        implementation: outbound.outbound.encoder_implementation.clone(),
                        power_efficient: outbound.outbound.power_efficient_encoder,
                        h264_profile,
                        h264_fmtp,
                    })
                })
            }
        },
        || {
            let cancel = cancel.clone();
            async move {
                tokio::select! {
                    _ = cancel.cancelled() => {},
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {},
                }
            }
        },
        origin,
        recovery,
    )
    .await;
}

// ---- #907 step 2/7: top-rung starvation guard --------------------------
//
// The field incident: the top simulcast rung stayed published at its full
// configured ceiling while the allocator funded it at ~3.6% of that (288kbps
// of 8,000,000), and the receiver's unconditional HIGH request (fixed
// separately in `transport::subscriber`) landed it on exactly that rung. A
// starved rung sitting at its full ceiling keeps asking the congestion
// controller for bandwidth the healthy lower rung could use instead. This
// guard, driven from the SAME `OutboundRtpStreamStats` poll
// `log_window_share_encoder_stats` already runs, THROTTLES the top rung's
// live ceiling once sustained starvation is observed, and periodically
// re-probes whether it can be restored, giving up after repeated failed
// probes -- the sender-side counterpart to the receiver-side downgrade/
// re-probe/give-up guard in `transport::subscriber`
// (`starvation_action`/`starvation_action_for_macos`).
//
// #907 adversarial review (counselors, two independent models) changed this
// mechanism twice from its first version; both changes are load-bearing:
//
// 1. This does NOT stop the rung (no `TrackUnpublished`, no unsubscribe, no
//    `encoding.active = false` -- the vendored SDK's public
//    `set_publishing_layer_parameters` cannot touch `active` at all, only
//    `max_bitrate`/`max_framerate`; see `apps/desktop/vendor/livekit/src/room/track/local_video_track.rs`).
//    It only shrinks the live bitrate ceiling to a small floor. A viewer
//    still subscribed to this rid keeps receiving SOME frames on it, likely
//    at degraded quality -- this mechanism alone does NOT make that rid
//    watchable. What actually stops a viewer from watching a still-degraded
//    rung is the RECEIVER's own starvation guard (`transport::subscriber`),
//    which (once its own critical timer bug is fixed -- see that module) now
//    reliably detects sustained bad quality even while frames keep arriving
//    and downgrades away from this rid on its own. This guard's actual job
//    is narrower and more honest than "fix the rung": reduce how much of the
//    link a rung nobody can use anyway keeps asking for, freeing that
//    capacity for the rung a downgraded viewer is actually watching. Do not
//    read a name like "the guard fixes the starved rung" into this code --
//    it reduces contention; the receiver decides what's watchable.
// 2. It reads its "what SHOULD this rid's ceiling be right now" answer FRESH
//    on every single poll, from the CURRENT `ShareQuality`/published size
//    (`quality`/`published_width`/`published_height`, all `Arc`-shared with
//    the same `PublishedTrack` that `set_quality` mutates), and identifies
//    the rid to guard via `FullShareSimulcastLadder::top_rid()` -- NOT a
//    frozen snapshot taken at guard-construction time, and NOT "whichever
//    configured layer has the largest bitrate" (at 4K Reduced quality, `q`'s
//    halved ceiling can exceed `h`'s, which would have silently guarded the
//    WRONG rung). A frozen/heuristic version raced Full/Reduced quality
//    flips and could restore stale values or misidentify the rung entirely;
//    see #907's adversarial-review findings for the exact scenarios.

/// Below this fraction of its OWN configured ceiling, a rung's allocator-
/// granted bitrate is starvation, not noise. 25% keeps real transient dips
/// (a brief congestion blip) from tripping the guard while catching the
/// field-observed case by a wide margin (3.6%).
const RUNG_STARVATION_GUARD_FRACTION: f64 = 0.25;
/// Consecutive 5s samples of sustained starvation before throttling (~15s) --
/// long enough that one bad sample can't trip it.
const RUNG_STARVATION_GUARD_TRIGGER_SAMPLES: u32 = 3;
/// Base consecutive-5s-sample interval before the FIRST re-probe (~30s).
/// Subsequent probe intervals back off exponentially -- see
/// `rung_starvation_probe_interval_samples` -- deliberately matching
/// `transport::subscriber`'s `STARVATION_PROBE_BASE`/`STARVATION_PROBE_MAX`/
/// `STARVATION_PROBE_FAILURE_CAP` cadence and failure cap by design (not
/// shared code across the publisher/subscriber module boundary, but kept
/// numerically identical on purpose): #907's adversarial review found the
/// FIRST version of this guard had NO failure cap at all and re-probed on a
/// fixed 30s cadence forever, which can beat against the receiver's own
/// independent probe/give-up cycle indefinitely (neither side has a shared
/// clock -- there is no way to phase-lock two independently-triggered
/// cycles over an SFU). Giving BOTH sides a real give-up state does not
/// eliminate every possible beat, but it guarantees the system reaches a
/// stable end state (sender throttled + receiver on LOW) instead of
/// oscillating forever once neither side is still actively intervening.
const RUNG_STARVATION_GUARD_PROBE_BASE_SAMPLES: u32 = 6;
/// Exponential backoff cap for repeated probe failures (~120s), matching
/// `transport::subscriber::STARVATION_PROBE_MAX`.
const RUNG_STARVATION_GUARD_PROBE_MAX_SAMPLES: u32 = 24;
/// Consecutive failed probes before the guard stops probing on the fast
/// 30s/60s/120s schedule and drops to the slow `GivenUp` cadence below --
/// matches `transport::subscriber::STARVATION_PROBE_FAILURE_CAP`.
const RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP: u32 = 3;
/// Re-probe interval once the guard has given up on the fast schedule, in
/// samples at the 5s poll cadence (~300s). #107: `GivenUp` used to be
/// ABSORBING -- a real 0.9.11 session entered it at 15:06:39 and pinned the
/// top rung at 50kbps for the remaining six minutes of the publish with no
/// path back. The number is taken from that trajectory, not picked round:
/// the incident's post-give-up tail ran ~6min, so a 300s cadence is the
/// LONGEST interval that still guarantees at least one recovery attempt
/// inside a dead window of the observed length (it would have probed at
/// ~15:11:39). Cost is bounded and tiny -- one 5s sample at the configured
/// ceiling per 300s, i.e. 1.7% of samples, against the alternative of a
/// permanent ~98% bitrate cut on the only rung anyone is watching.
const RUNG_STARVATION_GUARD_GIVEN_UP_PROBE_SAMPLES: u32 = 60;
/// Live ceiling applied to a throttled rung. Not literally 0: a nonzero
/// floor keeps the encoding "throttled but not degenerate" for whatever
/// brief window it takes libwebrtc to actually stop spending bitrate on it.
const RUNG_STARVATION_GUARD_THROTTLED_BITRATE_BPS: u64 = 50_000;
/// Delivered-fps floor below which a rung is not usefully rendering anything,
/// however it is being funded (#107 step 3: the guard read `target_bitrate`
/// -- FUNDING -- and never `frames_per_second` -- DELIVERY, so a rung funded
/// at 42kbps and delivering 0fps looked identical to a healthy one). Chosen
/// from the field trajectory: across the 75 post-give-up samples the top rung
/// never once exceeded 2.0fps (59 samples at 0.0, 15 at 1.0, 1 at 2.0) while
/// capture ran a healthy 29.4fps. 3.0 sits above every observed degraded
/// sample and an order of magnitude below healthy capture.
const RUNG_DELIVERY_DEGRADED_FPS: f64 = 3.0;
/// A rung counts as funded when the allocator grants it any nonzero bitrate
/// at all. Deliberately not a fraction of its ceiling: this is the
/// "does anything at all want this rung" question (#107 step 2), and the
/// field case answered it with a flat `target=0kbps` on `rid=q` in all 122
/// samples of the session.
const RUNG_FUNDED_MIN_BITRATE_BPS: f64 = 1.0;

// ---- #427: a wedged encoder is a recovery trigger, not a log line --------
//
// Field failure: VideoToolbox returns `-12912` once and then `-12915` for
// every subsequent frame, and the publication is dead for the rest of the
// process -- every later share publishes a track that carries zero RTP,
// including a different window at a different size. The #107 guard above
// ALREADY observes this state (`RungDelivery::DegradedFunded`, "suspect the
// encoder or the transport, not the allocator") and only logs it. The wedge
// guard below is the missing decision on top of the same poll: it separates
// "the encoder produced nothing" from "the link dropped it", and when that
// holds for long enough it asks the session -- which owns the share slot and
// the republish machinery -- for a bounded repair instead of publishing an
// empty track forever.
//
// Detection is deliberately BEHAVIOURAL, not code-based: libwebrtc's
// VideoToolbox error codes are logged inside the vendored encoder and never
// reach this crate, so a wedge is only observable as "funded, and the encoder
// produced zero frames". That also keeps this guard honest on Windows, where
// the Media Foundation encoder can fail the same way with a different code.

/// Consecutive 5s polls of a FUNDED stream with zero encoded frames before the
/// publication is treated as wedged (~15s). Deliberately the same window as
/// the #107 starvation guard's trigger: both read one poll, and neither may
/// act on a single noisy sample.
const ENCODER_WEDGE_TRIGGER_SAMPLES: u32 = 3;
/// Recovery steps ONE publication may spend: the first recreates the encoder
/// (republish at the same geometry), the second republishes onto the software
/// H.264 encoder. Bounded per publication on purpose -- the failure being
/// fixed is "never recovers", while an unbounded loop here would republish a
/// genuinely broken share forever. A publication that exhausts both steps is
/// reported once and then left alone.
const ENCODER_WEDGE_MAX_RECOVERY_STEPS: u32 = 2;
/// #528: producing 5s polls (~5 min) a share pinned to the software encoder
/// must log before its one hardware probe. A false-positive wedge otherwise
/// cost the share VideoToolbox for its whole life.
const ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES: u32 = 60;

/// One poll's encoder-OUTPUT evidence for the wedge guard.
///
/// `frames_encoded` is the DELTA across the poll interval (the caller already
/// computes it for the wire diagnostic), not the cumulative counter: a delta
/// of zero means the encoder really produced nothing this interval, whereas a
/// cumulative value latched from before a stall would keep looking alive --
/// the same "latch makes a dead rung look healthy" trap `LowerRungActivity`
/// documents for `frame_width`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct EncoderOutputSample {
    /// Frames the source accepted this interval (delta). Zero means the
    /// encoder was given nothing (minimized or occluded window): idle, not
    /// wedged (#427). The static-window idle re-push still counts as input.
    frames_pushed: u64,
    frames_encoded: u64,
    target_bitrate_bps: f64,
    frames_per_second: f64,
}

impl EncoderOutputSample {
    /// Funded AND producing nothing. An UNFUNDED stream (target 0bps) may
    /// legitimately encode nothing -- the allocator asked for no layer -- so
    /// it is never wedge evidence, exactly as `rung_is_starved` refuses a zero
    /// target as starvation. The delivered-fps arm is the #107 threshold, so a
    /// stream that encodes a token frame but delivers nothing at all is still
    /// caught by the same evidence the field log line already names.
    fn looks_wedged(&self) -> bool {
        self.target_bitrate_bps >= RUNG_FUNDED_MIN_BITRATE_BPS
            && self.frames_pushed > 0
            && self.frames_encoded == 0
            && self.frames_per_second < RUNG_DELIVERY_DEGRADED_FPS
    }
}

/// What the guard asks the session to do, in escalation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncoderRecoveryStep {
    /// Recreate the encoder by republishing the track at its current
    /// geometry/quality. The fresh VideoToolbox session is the cheap fix for a
    /// session that is wedged rather than unavailable.
    Republish,
    /// Republish onto libwebrtc's software H.264 encoder: after a recreate
    /// attempt, a VT session that is STILL unavailable (`-12915`) must not keep
    /// publishing an empty track.
    FallBackToSoftware,
}

impl EncoderRecoveryStep {
    /// Short phrase for log lines and the session-side republish reason.
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Republish => "recreate the encoder",
            Self::FallBackToSoftware => "fall back to the software H.264 encoder",
        }
    }

    /// Whether the replacement publication for this step uses the software
    /// H.264 encoder. One answer for both sessions (macOS + Windows, #525).
    pub(crate) fn forces_software_encoder(self) -> bool {
        self == Self::FallBackToSoftware
    }

    /// The share's spent recovery budget once this step is taken. The
    /// replacement publication inherits it, so the escalation continues
    /// instead of restarting (#427/#525).
    pub(crate) fn steps_used_after(self) -> u32 {
        match self {
            Self::Republish => 1,
            Self::FallBackToSoftware => 2,
        }
    }

    fn diagnostic_tag(self) -> EncoderWedgeActionTag {
        match self {
            Self::Republish => EncoderWedgeActionTag::Republish,
            Self::FallBackToSoftware => EncoderWedgeActionTag::SoftwareEncoder,
        }
    }
}

/// What one wedge-recovery republish attempt achieved (#527).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WedgeRecoveryAttempt {
    /// The replacement became the share's track.
    Replaced,
    /// Nothing left to repair: the share stopped, or another republish already
    /// replaced the wedged publication (and inherited the sticky settings).
    NoLongerNeeded,
    /// The wedged publication is still the live one: the republish was
    /// superseded by a request that never replaced it, or the publish failed.
    NotReplaced,
}

/// Pause before the one retry, so a superseding republish can settle first.
pub(crate) const WEDGE_RECOVERY_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// Run one wedge-recovery step for either session (#527). The guard already
/// spent this step on the wedged publication, so a step that leaves that
/// publication live would strand the share on an empty track: retry once, and
/// if the LAST step still fails, report it instead of going quiet.
/// `attempt(is_retry)` performs one republish and classifies it.
pub(crate) async fn drive_wedge_recovery_step<Fut>(
    step: EncoderRecoveryStep,
    // #528: the share's exhaustion flag; `None` reports on every call.
    share_exhaustion_reported: Option<Arc<AtomicBool>>,
    mut attempt: impl FnMut(bool) -> Fut,
) -> WedgeRecoveryAttempt
where
    Fut: std::future::Future<Output = WedgeRecoveryAttempt>,
{
    let first = attempt(false).await;
    if first != WedgeRecoveryAttempt::NotReplaced {
        return first;
    }
    log::warn!(
        "publisher: wedged-encoder recovery ({}) left the wedged publication live; retrying once in {:.1}s (#527)",
        step.description(),
        WEDGE_RECOVERY_RETRY_DELAY.as_secs_f64()
    );
    tokio::time::sleep(WEDGE_RECOVERY_RETRY_DELAY).await;
    let retried = attempt(true).await;
    if retried == WedgeRecoveryAttempt::NotReplaced {
        if step.steps_used_after() >= ENCODER_WEDGE_MAX_RECOVERY_STEPS {
            log::warn!(
                "publisher: wedged-encoder recovery ({}) failed twice; the share is left on an empty track -- reopen the share to retry the encoder (#527)",
                step.description()
            );
            // Once per share: the wedged publication's guard, still live, would
            // otherwise report the same exhaustion again (#528).
            if !share_exhaustion_reported.is_some_and(|flag| flag.swap(true, Ordering::SeqCst)) {
                report_encoder_wedge(crate::logging::SentryDiagnosticEvent::EncoderWedgeExhausted(
                    crate::logging::EncoderWedgeDiagnostic {
                        action: EncoderWedgeActionTag::RecoveryRepublishFailed,
                    },
                ));
            }
        } else {
            // A step remains: the wedged publication's guard escalates to it.
            log::warn!(
                "publisher: wedged-encoder recovery ({}) failed twice; the next wedge trigger escalates (#527)",
                step.description()
            );
        }
    }
    retried
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncoderWedgeDecision {
    /// Producing frames, or unfunded. Nothing to do.
    Healthy,
    /// Wedged, but below the trigger window.
    Suspect,
    /// Wedged long enough to act: request this recovery step.
    Recover(EncoderRecoveryStep),
    /// Wedged and out of recovery budget. Reported once, never re-requested.
    Exhausted,
    /// #528: healthy on software long enough: try the hardware encoder once.
    ProbeHardware,
}

/// Hysteresis for #427. Pure and unit-testable without a live encoder: it takes
/// one poll's output evidence and returns the next decision. The caller applies
/// the live republish only on `Recover` (see
/// `apply_encoder_wedge_guard_sample`).
#[derive(Debug, Default)]
struct EncoderWedgeGuard {
    consecutive_zero_encode_samples: u32,
    /// Steps actually TAKEN (a wired action ran). An unwired request never
    /// counts, so it cannot fake "after 2 recovery steps" (#525).
    recovery_steps: u32,
    reported_exhausted: bool,
    /// No recovery action is wired: reported once, then never requested again
    /// (later wedged polls are `Suspect` warnings), instead of spending budget
    /// it cannot use and then reporting a fake `Exhausted`.
    not_wired: bool,
    /// #528: the share's exhaustion flag, so a republication of an exhausted
    /// share does not report it again. `None` keeps the per-guard flag only.
    share_exhaustion_reported: Option<Arc<AtomicBool>>,
    /// #528: this publication may ask for the one hardware probe.
    hardware_probe_armed: bool,
    hardware_probe_requested: bool,
    /// Producing polls toward the probe; the share's counter when armed.
    consecutive_producing_samples: Arc<AtomicU32>,
}

impl EncoderWedgeGuard {
    /// The guard a publication starts with: the share's spent budget, its
    /// exhaustion flag and whether its one hardware probe is still open.
    fn for_publication(recovery: Option<&EncoderWedgeRecovery>) -> Self {
        Self {
            recovery_steps: recovery.map(EncoderWedgeRecovery::steps_used).unwrap_or(0),
            share_exhaustion_reported: recovery
                .and_then(|recovery| recovery.share_exhaustion_reported.clone()),
            hardware_probe_armed: recovery.is_some_and(EncoderWedgeRecovery::has_hardware_probe),
            consecutive_producing_samples: recovery
                .and_then(|recovery| recovery.hardware_probe_healthy_polls.clone())
                .unwrap_or_default(),
            ..Self::default()
        }
    }

    fn observe(&mut self, sample: EncoderOutputSample) -> EncoderWedgeDecision {
        if !sample.looks_wedged() {
            // Any produced frame (or an unfunded layer) clears the streak. The
            // recovery budget is NOT refilled: it is per publication, so a
            // share that flaps between wedged and healthy cannot turn this into
            // a republish loop.
            self.consecutive_zero_encode_samples = 0;
            // #528: only polls that really encoded count as "healthy"; an idle
            // or unfunded poll proves nothing about the encoder either way.
            let producing = if sample.frames_encoded > 0 {
                self.consecutive_producing_samples.fetch_add(1, Ordering::SeqCst).saturating_add(1)
            } else {
                self.consecutive_producing_samples.load(Ordering::SeqCst)
            };
            if self.hardware_probe_armed
                && !self.hardware_probe_requested
                && producing >= ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES
            {
                self.hardware_probe_requested = true;
                return EncoderWedgeDecision::ProbeHardware;
            }
            return EncoderWedgeDecision::Healthy;
        }
        self.consecutive_producing_samples.store(0, Ordering::SeqCst);
        self.consecutive_zero_encode_samples =
            self.consecutive_zero_encode_samples.saturating_add(1);
        if self.consecutive_zero_encode_samples < ENCODER_WEDGE_TRIGGER_SAMPLES || self.not_wired {
            return EncoderWedgeDecision::Suspect;
        }
        if self.recovery_steps >= ENCODER_WEDGE_MAX_RECOVERY_STEPS {
            if self.reported_exhausted {
                return EncoderWedgeDecision::Suspect;
            }
            self.reported_exhausted = true;
            if self
                .share_exhaustion_reported
                .as_ref()
                .is_some_and(|flag| flag.swap(true, Ordering::SeqCst))
            {
                // An earlier publication of this share already reported it.
                return EncoderWedgeDecision::Suspect;
            }
            return EncoderWedgeDecision::Exhausted;
        }
        let step = if self.recovery_steps == 0 {
            EncoderRecoveryStep::Republish
        } else {
            EncoderRecoveryStep::FallBackToSoftware
        };
        // The budget is spent in `record_recovery_request`, once the caller
        // knows whether an action actually ran (#525). Restart the streak: the NEXT escalation must be justified by another
        // full trigger window of wedge evidence AFTER this recovery, not by the
        // samples that led to it.
        self.consecutive_zero_encode_samples = 0;
        EncoderWedgeDecision::Recover(step)
    }

    /// Apply the outcome of a `Recover` decision: a wired action spends one
    /// step; an unwired publication is marked and never asks again.
    fn record_recovery_request(&mut self, requested: bool) {
        if requested {
            self.recovery_steps += 1;
        } else {
            self.not_wired = true;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RungFundingState {
    /// Publishing at its full configured ceiling; funding looks fine (or
    /// hasn't yet been sustained-starved long enough to say otherwise).
    Funded,
    /// Ceiling shrunk to `RUNG_STARVATION_GUARD_THROTTLED_BITRATE_BPS` after
    /// sustained starvation at the configured ceiling. The rung is NOT
    /// stopped -- see this section's module doc comment for why that
    /// distinction matters.
    Throttled,
    /// Ceiling was just restored to its configured value for exactly one
    /// sample interval, to test whether funding has recovered.
    Probing,
    /// Gave up on the fast probe schedule after
    /// `RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP` failed probes: stays
    /// throttled and re-probes only on the slow
    /// `RUNG_STARVATION_GUARD_GIVEN_UP_PROBE_SAMPLES` (~300s) cadence.
    ///
    /// #107: this state used to be ABSORBING -- once entered, nothing but a
    /// focus/quality switch or a republish could leave it, and a real
    /// session sat here at 50kbps for its final six minutes. "Give up" now
    /// means "probe rarely", never "never probe again". It is also still
    /// re-evaluated every sample, so an external change (a quality switch, a
    /// new subscriber, a recovered bandwidth estimate) is recognized
    /// immediately without waiting out the slow interval.
    GivenUp,
}

/// Whether this sample's OTHER rungs give the guard anything to protect
/// (#107 step 2). The guard's whole premise is "throttle the starved top
/// rung so it stops competing with the funded lower rung for bandwidth" --
/// if there is no such lower rung, throttling the top rung protects nothing
/// and strictly reduces what the only viewer receives.
///
/// Both signals are read from the SAME outbound-rtp stats poll that feeds
/// the guard, so no cross-module plumbing is needed to answer it:
///
/// * `funded` -- some other rung has a nonzero allocator-granted
///   `target_bitrate`. This is retained for diagnostics, but is not enough
///   to justify a top-rung throttle while the lower encoder is still silent.
/// * `delivering` -- some other rung reports nonzero `frames_per_second`;
///   this is the sender/output evidence required before reducing the top.
///
/// `frame_width`/`frame_height` are deliberately NOT used: they latch at the
/// last encoded size and would keep a long-idle rung looking alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct LowerRungActivity {
    funded: bool,
    delivering: bool,
}

impl LowerRungActivity {
    /// Is there a lower rung whose bandwidth is worth protecting? Field case
    /// (#107): `rid=q` read `target=0kbps encoded=0x0 fps=0.0` in all 122
    /// samples -> `false`, so the top rung's ceiling must be left alone.
    /// Require actual lower-rung delivery, not merely allocator funding:
    /// funding can briefly precede encoder output during convergence, and
    /// throttling the only delivering rung during that window is harmful.
    /// Original case (#907): `q` was funded at ~2.58Mbps and delivering 30fps
    /// over a 2.58Mbps link -> `true`, so the throttle still fires.
    fn worth_protecting(self) -> bool {
        self.delivering
    }
}

/// One rung's numbers from a single outbound-rtp stats poll. The guard reads
/// FUNDING (`target_bitrate_bps`) and DELIVERY (`frames_per_second`)
/// together -- #107 step 3 -- and reads every OTHER rung's sample too, so it
/// can check its own premise before acting.
#[derive(Debug, Clone, PartialEq)]
struct RungSample {
    rid: String,
    target_bitrate_bps: f64,
    frames_per_second: f64,
}

impl RungSample {
    fn is_funded(&self) -> bool {
        self.target_bitrate_bps >= RUNG_FUNDED_MIN_BITRATE_BPS
    }

    fn is_delivering(&self) -> bool {
        self.frames_per_second > 0.0
    }
}

/// Summarize every rung EXCEPT `guarded_rid` from one poll's samples.
fn lower_rung_activity(samples: &[RungSample], guarded_rid: &str) -> LowerRungActivity {
    samples
        .iter()
        .filter(|sample| sample.rid != guarded_rid)
        .fold(LowerRungActivity::default(), |acc, sample| LowerRungActivity {
            funded: acc.funded || sample.is_funded(),
            delivering: acc.delivering || sample.is_delivering(),
        })
}

/// Is this one sample starved, relative to the rung's CURRENT configured
/// ceiling (looked up fresh every poll -- see `log_window_share_encoder_stats`)?
/// A zero target is no current receiver demand for this layer, not evidence
/// that an active layer is congested; it must not start the throttle streak.
/// Comparing against the live, possibly-throttled ceiling instead would make
/// "starved" trivially true forever once throttled; the caller always passes
/// the fresh CONFIGURED value, never whatever this guard last wrote.
fn rung_is_starved(target_bitrate_bps: u64, configured_max_bitrate_bps: u64) -> bool {
    target_bitrate_bps > 0
        && configured_max_bitrate_bps > 0
        && (target_bitrate_bps as f64)
            < RUNG_STARVATION_GUARD_FRACTION * configured_max_bitrate_bps as f64
}

/// Probe interval after `consecutive_probe_failures` (30s, 60s, 120s,
/// capped), in samples at the 5s poll cadence. Mirrors
/// `transport::subscriber::starvation_probe_delay`.
fn rung_starvation_probe_interval_samples(consecutive_probe_failures: u32) -> u32 {
    let multiplier = 1u32 << consecutive_probe_failures.min(2);
    RUNG_STARVATION_GUARD_PROBE_BASE_SAMPLES
        .saturating_mul(multiplier)
        .min(RUNG_STARVATION_GUARD_PROBE_MAX_SAMPLES)
}

/// One hysteresis step of the starvation guard's state machine. Pure and
/// unit-testable without a live encoder: takes the current state, whether
/// THIS sample was starved, whether any OTHER rung is worth protecting
/// (#107 -- the guard's premise), and the running consecutive-sample and
/// consecutive-probe-failure counts; returns the next counts and next state.
/// The caller applies the live SDK call only on an actual state change (see
/// `apply_rung_starvation_guard_sample`).
///
/// `lower_rung_worth_protecting == false` is a hard override in EVERY state:
/// with no lower-rung delivery to protect, throttling the top rung is pure
/// loss, so the machine both refuses to enter `Throttled` and leaves it (and
/// `GivenUp`) immediately if the lower rung goes dark mid-throttle. That
/// second direction is also a real recovery route -- a subscriber dropping
/// off the low rung, or a transient before its encoder produces output, is
/// exactly the kind of condition #107 requires the guard to notice.
fn rung_starvation_next_state(
    current: RungFundingState,
    sample_starved: bool,
    lower_rung_worth_protecting: bool,
    consecutive_samples: u32,
    consecutive_probe_failures: u32,
) -> (u32, u32, RungFundingState) {
    if !lower_rung_worth_protecting {
        // #107: the premise does not hold. Restore (or keep) the configured
        // ceiling regardless of how starved this rung looks -- the starvation
        // is real, but throttling is not the answer to it when the only rung
        // with demand is the one being throttled.
        return (0, 0, RungFundingState::Funded);
    }
    match current {
        RungFundingState::Funded => {
            if sample_starved {
                let count = consecutive_samples + 1;
                if count >= RUNG_STARVATION_GUARD_TRIGGER_SAMPLES {
                    (0, 0, RungFundingState::Throttled)
                } else {
                    (count, 0, RungFundingState::Funded)
                }
            } else {
                (0, 0, RungFundingState::Funded)
            }
        }
        RungFundingState::Throttled => {
            if !sample_starved {
                // The fresh sample already shows healthy funding against the
                // CURRENT configured ceiling -- either an external reset
                // (e.g. a quality change re-wrote all layer parameters) or
                // genuine recovery. Either way there is no need to wait out
                // the probe interval; the evidence has already arrived.
                return (0, 0, RungFundingState::Funded);
            }
            let count = consecutive_samples + 1;
            let interval = rung_starvation_probe_interval_samples(consecutive_probe_failures);
            if count >= interval {
                (0, consecutive_probe_failures, RungFundingState::Probing)
            } else {
                (
                    count,
                    consecutive_probe_failures,
                    RungFundingState::Throttled,
                )
            }
        }
        // The probe sample decides immediately: no need to re-accumulate the
        // trigger threshold, since the probe itself IS the fresh evidence.
        RungFundingState::Probing => {
            if sample_starved {
                let failures = consecutive_probe_failures.saturating_add(1);
                if failures >= RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP {
                    (0, failures, RungFundingState::GivenUp)
                } else {
                    (0, failures, RungFundingState::Throttled)
                }
            } else {
                (0, 0, RungFundingState::Funded)
            }
        }
        RungFundingState::GivenUp => {
            // Still recognize an external recovery (e.g. a quality switch)
            // on the very next sample...
            if !sample_starved {
                return (0, 0, RungFundingState::Funded);
            }
            // ...and, #107, keep probing on our OWN initiative on the slow
            // ~300s cadence. This state is no longer absorbing: a link that
            // recovers ten minutes in is not punished for the rest of the
            // meeting.
            let count = consecutive_samples + 1;
            if count >= RUNG_STARVATION_GUARD_GIVEN_UP_PROBE_SAMPLES {
                (0, consecutive_probe_failures, RungFundingState::Probing)
            } else {
                (count, consecutive_probe_failures, RungFundingState::GivenUp)
            }
        }
    }
}

/// How a rung's delivery looks this sample, independent of how it is funded
/// (#107 step 3). "Funded but delivering ~0fps" is its own condition with
/// its own log line -- it is NOT the same failure as "unfunded", and the
/// pre-#107 guard could not tell them apart because it only ever read
/// `target_bitrate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RungDelivery {
    /// Delivering at or above `RUNG_DELIVERY_DEGRADED_FPS`.
    Healthy,
    /// Sustained near-zero delivered fps while the allocator is starving this
    /// rung.
    DegradedUnfunded,
    /// Sustained near-zero delivered fps even though the allocator IS funding
    /// this rung at or above the starvation fraction of its ceiling. Points
    /// at the media path (encoder clamp, transport), not at allocation.
    DegradedFunded,
}

/// Guard state for the one rung this track's guard protects (the ladder's
/// top rid, per `FullShareSimulcastLadder::top_rid()` -- never "whichever
/// layer has the largest bitrate," which picks the WRONG rung at 4K Reduced
/// quality; see this section's module doc comment).
struct RungStarvationGuard {
    rid: String,
    state: RungFundingState,
    consecutive_samples: u32,
    consecutive_probe_failures: u32,
    /// Consecutive samples this rung delivered below
    /// `RUNG_DELIVERY_DEGRADED_FPS` (#107 step 3).
    consecutive_low_fps_samples: u32,
    /// Delivery condition last REPORTED, so a degradation episode logs once
    /// on entry and once on recovery -- never per sample (#905).
    reported_delivery: RungDelivery,
    /// Whether the "starved but nothing to protect" refusal has already been
    /// reported for the current episode (#107 step 2), same once-per-episode
    /// rule.
    reported_premise_refusal: bool,
}

/// What one observed sample asks the caller to do. `state_change` is
/// `Some` only when the guard's funding state actually changed THIS sample,
/// so the caller knows exactly when to touch the live sender (#907 step 7:
/// one line per state change, never per frame/sample).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RungObservation {
    state_change: Option<RungFundingState>,
    /// `Some` when the delivery condition changed this sample -- one warn on
    /// entering a degraded episode, one on leaving it.
    delivery_change: Option<RungDelivery>,
    /// True on the sample where the guard first refuses to throttle because
    /// no other rung is worth protecting (#107).
    premise_refused: bool,
}

impl RungStarvationGuard {
    /// Only guards a track with more than one published layer: a
    /// non-simulcast (single-layer) publish has no other rung to fall back
    /// to, so throttling its only layer would meaningfully degrade the whole
    /// share for no offsetting benefit (no lower rung to free capacity for).
    ///
    /// #107 generalizes this same reasoning to RUNTIME: a two-layer publish
    /// whose second layer nobody is subscribed to is, for the purposes of
    /// this guard, exactly as unprotectable as a single-layer one -- see
    /// `LowerRungActivity`.
    fn for_rid(rid: &str, layer_count: usize) -> Option<Self> {
        if layer_count < 2 {
            return None;
        }
        Some(Self {
            rid: rid.to_string(),
            state: RungFundingState::Funded,
            consecutive_samples: 0,
            consecutive_probe_failures: 0,
            consecutive_low_fps_samples: 0,
            reported_delivery: RungDelivery::Healthy,
            reported_premise_refusal: false,
        })
    }

    /// Apply one new poll's worth of samples, given this rid's CURRENT
    /// configured ceiling (looked up fresh by the caller every poll -- see
    /// `log_window_share_encoder_stats`). `lower` summarizes every OTHER
    /// rung from the SAME poll, which is what lets the guard check its own
    /// premise before acting (#107).
    fn observe(
        &mut self,
        sample: &RungSample,
        lower: LowerRungActivity,
        configured_bitrate_bps: u64,
    ) -> RungObservation {
        let starved = rung_is_starved(sample.target_bitrate_bps as u64, configured_bitrate_bps);
        let protectable = lower.worth_protecting();

        let mut observation = RungObservation::default();

        // -- premise (#107 step 2) ---------------------------------------
        if starved && !protectable {
            if !self.reported_premise_refusal {
                self.reported_premise_refusal = true;
                observation.premise_refused = true;
            }
        } else {
            self.reported_premise_refusal = false;
        }

        // -- funding state machine ---------------------------------------
        let (count, failures, next_state) = rung_starvation_next_state(
            self.state,
            starved,
            protectable,
            self.consecutive_samples,
            self.consecutive_probe_failures,
        );
        self.consecutive_samples = count;
        self.consecutive_probe_failures = failures;
        if next_state != self.state {
            self.state = next_state;
            observation.state_change = Some(next_state);
        }

        // -- delivery (#107 step 3) --------------------------------------
        // Deliberately evaluated AFTER the funding machine and independently
        // of it: a rung can be perfectly funded and still deliver nothing,
        // which is precisely the case the pre-#107 guard could not see.
        if sample.frames_per_second < RUNG_DELIVERY_DEGRADED_FPS {
            self.consecutive_low_fps_samples = self.consecutive_low_fps_samples.saturating_add(1);
        } else {
            self.consecutive_low_fps_samples = 0;
        }
        let delivery = if self.consecutive_low_fps_samples >= RUNG_STARVATION_GUARD_TRIGGER_SAMPLES {
            // A zero target is intentionally not `starved` (it means no
            // current demand), but it is still not funded. Keep the bounded
            // diagnostic honest instead of reporting "funded at 0kbps".
            if !sample.is_funded() || starved {
                RungDelivery::DegradedUnfunded
            } else {
                RungDelivery::DegradedFunded
            }
        } else {
            RungDelivery::Healthy
        };
        if delivery != self.reported_delivery {
            self.reported_delivery = delivery;
            observation.delivery_change = Some(delivery);
        }

        observation
    }

    /// The live `(max_bitrate, max_framerate)` this guard's rid should carry
    /// after transitioning to `state`, given the CURRENT configured ceiling
    /// (fetched fresh by the caller). `Probing` and `Funded` both restore the
    /// current configured ceiling -- the only difference between them is
    /// bookkeeping (whether the NEXT sample is judged as a probe result).
    /// `GivenUp` keeps the throttled floor (it is only entered FROM
    /// `Probing` while still starved).
    fn live_parameters_for(
        state: RungFundingState,
        configured_bitrate_bps: u64,
        configured_framerate: f64,
    ) -> (u64, f64) {
        match state {
            RungFundingState::Funded | RungFundingState::Probing => {
                (configured_bitrate_bps, configured_framerate)
            }
            RungFundingState::Throttled | RungFundingState::GivenUp => (
                RUNG_STARVATION_GUARD_THROTTLED_BITRATE_BPS,
                configured_framerate,
            ),
        }
    }
}

/// One full guard tick: observe this poll's samples, apply the resulting
/// ceiling change to the live sender, log the transition. Production
/// (`log_window_share_encoder_stats`) and tests drive THIS function, so a
/// test exercises the real observation -> decision -> layer-parameter chain
/// and not merely the pure state machine underneath it; only the libwebrtc
/// stats poll and the SDK setter are substituted (the same effect-injection
/// shape as `log_encoder_once_with`).
///
/// `apply` receives `(rid, max_bitrate, max_framerate)` and returns whatever
/// the SDK call reported, for the log line.
fn apply_rung_starvation_guard_sample(
    guard: &mut RungStarvationGuard,
    samples: &[RungSample],
    configured_top: Option<&(String, u64, f64)>,
    apply: &mut dyn FnMut(&str, u64, f64) -> String,
) {
    let Some(sample) = samples.iter().find(|sample| sample.rid == guard.rid) else {
        return;
    };
    let Some((_, configured_bitrate_bps, configured_framerate)) = configured_top else {
        return;
    };
    let lower = lower_rung_activity(samples, &guard.rid);
    let observation = guard.observe(sample, lower, *configured_bitrate_bps);

    if observation.premise_refused {
        log::warn!(
            "publisher: window-share top rung rid={} is starved (target {:.0}kbps < {:.0}% of its configured {}kbps ceiling) but NOT throttling it: no lower rung is delivering (lower rungs funded={} delivering={}), so throttling would protect nothing and would degrade the only rung with demand -- reporting the link as degraded instead (#107)",
            guard.rid,
            sample.target_bitrate_bps / 1000.0,
            RUNG_STARVATION_GUARD_FRACTION * 100.0,
            configured_bitrate_bps / 1000,
            lower.funded,
            lower.delivering,
        );
    }

    if let Some(new_state) = observation.state_change {
        let (max_bitrate, max_framerate) =
            RungStarvationGuard::live_parameters_for(new_state, *configured_bitrate_bps, *configured_framerate);
        let result = apply(&guard.rid, max_bitrate, max_framerate);
        match new_state {
            RungFundingState::Throttled => log::warn!(
                "publisher: window-share top rung rid={} sustained-starved (target {:.0}kbps < {:.0}% of its configured {}kbps ceiling for {} samples) -- throttling its ceiling to {}kbps so it stops competing with the funded lower rung for bandwidth (this does NOT stop the rung -- see module doc comment); will re-probe in ~{}s (#907) [set_publishing_layer_parameters: {}]",
                guard.rid,
                sample.target_bitrate_bps / 1000.0,
                RUNG_STARVATION_GUARD_FRACTION * 100.0,
                configured_bitrate_bps / 1000,
                RUNG_STARVATION_GUARD_TRIGGER_SAMPLES,
                max_bitrate / 1000,
                rung_starvation_probe_interval_samples(guard.consecutive_probe_failures) * 5,
                result
            ),
            RungFundingState::Probing => log::warn!(
                "publisher: window-share top rung rid={} restoring configured {}kbps ceiling for one sample to probe whether funding recovered (probe attempt {}, fast-schedule cap {}) (#907/#107) [set_publishing_layer_parameters: {}]",
                guard.rid,
                configured_bitrate_bps / 1000,
                guard.consecutive_probe_failures + 1,
                RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP,
                result
            ),
            RungFundingState::Funded => log::warn!(
                "publisher: window-share top rung rid={} restored to its configured {}kbps ceiling (target {:.0}kbps, lower rungs funded={} delivering={}) (#907/#107) [set_publishing_layer_parameters: {}]",
                guard.rid,
                configured_bitrate_bps / 1000,
                sample.target_bitrate_bps / 1000.0,
                lower.funded,
                lower.delivering,
                result
            ),
            RungFundingState::GivenUp => log::warn!(
                "publisher: window-share top rung rid={} gave up after {} failed recovery probes -- throttled to {}kbps, will keep re-probing every ~{}s (#907/#107: this state is NOT terminal) [set_publishing_layer_parameters: {}]",
                guard.rid,
                RUNG_STARVATION_GUARD_PROBE_FAILURE_CAP,
                max_bitrate / 1000,
                RUNG_STARVATION_GUARD_GIVEN_UP_PROBE_SAMPLES * 5,
                result
            ),
        }
    }

    match observation.delivery_change {
        Some(RungDelivery::DegradedUnfunded) => log::warn!(
            "publisher: window-share DEGRADED -- top rung rid={} has delivered {:.1}fps (below {:.1}) for {} consecutive samples and is UNFUNDED (target {:.0}kbps of a configured {}kbps ceiling); the share is still published but a viewer is seeing next to nothing (#107)",
            guard.rid,
            sample.frames_per_second,
            RUNG_DELIVERY_DEGRADED_FPS,
            guard.consecutive_low_fps_samples,
            sample.target_bitrate_bps / 1000.0,
            configured_bitrate_bps / 1000,
        ),
        Some(RungDelivery::DegradedFunded) => log::warn!(
            "publisher: window-share DEGRADED -- top rung rid={} is FUNDED at {:.0}kbps (of a configured {}kbps ceiling) yet has delivered only {:.1}fps (below {:.1}) for {} consecutive samples; funding is not the constraint here -- suspect the encoder or the transport, not the allocator (#107)",
            guard.rid,
            sample.target_bitrate_bps / 1000.0,
            configured_bitrate_bps / 1000,
            sample.frames_per_second,
            RUNG_DELIVERY_DEGRADED_FPS,
            guard.consecutive_low_fps_samples,
        ),
        Some(RungDelivery::Healthy) => log::warn!(
            "publisher: window-share recovered -- top rung rid={} is delivering {:.1}fps again (target {:.0}kbps) (#107)",
            guard.rid,
            sample.frames_per_second,
            sample.target_bitrate_bps / 1000.0,
        ),
        None => {}
    }
}

/// Counts a frame the SOURCE accepted (`source_accepted`), not one merely
/// handed over: a rejected `capture_frame` never reached the encoder. The #427
/// wedge guard reads this counter's delta; if it stayed at 0, detection and
/// both Sentry events would go silent on every platform.
fn note_frame_pushed(counter: &std::sync::atomic::AtomicU64, outcome: Option<PublishedFrameTiming>) {
    if outcome.is_some_and(|timing| timing.source_accepted) {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Builds one poll's guard evidence, advancing the pushed-frame baseline. The
/// stats loop and the tests both go through this, so the input term cannot be
/// dropped from production while a test still passes.
fn encoder_output_sample_for_poll(
    pushed_total: u64,
    pushed_prev: &mut u64,
    d_encoded: u64,
    target_bitrate_bps: f64,
    frames_per_second: f64,
) -> EncoderOutputSample {
    let frames_pushed = pushed_total.saturating_sub(*pushed_prev);
    *pushed_prev = pushed_total;
    EncoderOutputSample {
        frames_pushed,
        frames_encoded: d_encoded,
        target_bitrate_bps,
        frames_per_second,
    }
}

/// One wedge-guard tick: observe this poll, log the transition, and -- on a
/// decision that carries one -- request EXACTLY ONE recovery step. Production
/// (`log_window_share_encoder_stats`) and tests both drive THIS function, so a
/// test exercises the real observation -> decision -> request chain and not
/// merely the pure state machine underneath it; only the session-owned
/// republish action is substituted (the same effect-injection shape as
/// `apply_rung_starvation_guard_sample`).
///
/// `request_recovery` returns whether a recovery action was actually wired: a
/// publication created without one (the camera path, `session_stub`'s test
/// publishes) must log the wedge rather than silently claim it acted.
fn apply_encoder_wedge_guard_sample(
    guard: &mut EncoderWedgeGuard,
    sample: EncoderOutputSample,
    request_recovery: &mut dyn FnMut(EncoderRecoveryStep) -> bool,
    request_hardware_probe: &mut dyn FnMut() -> bool,
) {
    match guard.observe(sample) {
        EncoderWedgeDecision::Healthy => {}
        EncoderWedgeDecision::ProbeHardware => {
            if request_hardware_probe() {
                log::info!(
                    "publisher: software encoder produced frames for {} consecutive polls; probing the hardware encoder once (#528)",
                    ENCODER_HARDWARE_PROBE_HEALTHY_SAMPLES,
                );
            }
        }
        EncoderWedgeDecision::Suspect => log::warn!(
            "publisher: window-share encoder produced 0 frames this interval while funded at {:.0}kbps (delivered {:.1}fps, {} frames pushed this interval) for {} consecutive samples; below the {}sample #427 wedge trigger, watching",
            sample.target_bitrate_bps / 1000.0,
            sample.frames_per_second,
            sample.frames_pushed,
            guard.consecutive_zero_encode_samples,
            ENCODER_WEDGE_TRIGGER_SAMPLES,
        ),
        EncoderWedgeDecision::Recover(step) => {
            let first_for_share = guard.recovery_steps == 0;
            let requested = request_recovery(step);
            guard.record_recovery_request(requested);
            // One report per share: the first trigger, with what was done.
            if first_for_share {
                let action = if requested { step.diagnostic_tag() } else { EncoderWedgeActionTag::NotWired };
                report_encoder_wedge(crate::logging::SentryDiagnosticEvent::EncoderWedged(
                    crate::logging::EncoderWedgeDiagnostic { action },
                ));
            }
            if requested {
                log::warn!(
                    "publisher: window-share encoder WEDGED -- 0 frames encoded while funded at {:.0}kbps (delivered {:.1}fps) for {} samples; recovery step {}/{}: {} (#427)",
                    sample.target_bitrate_bps / 1000.0,
                    sample.frames_per_second,
                    ENCODER_WEDGE_TRIGGER_SAMPLES,
                    guard.recovery_steps,
                    ENCODER_WEDGE_MAX_RECOVERY_STEPS,
                    step.description(),
                );
            } else {
                let (level, line) = encoder_wedge_not_wired_log_line(sample, step);
                log::log!(level, "{line}");
            }
        }
        EncoderWedgeDecision::Exhausted => {
            let (level, line) = encoder_wedge_exhausted_log_line(sample);
            log::log!(level, "{line}");
            report_encoder_wedge(crate::logging::SentryDiagnosticEvent::EncoderWedgeExhausted(
                crate::logging::EncoderWedgeDiagnostic { action: EncoderWedgeActionTag::Exhausted },
            ));
        }
    }
}

/// The two wedge lines that used to be `log::error!`. Never ERROR: `sentry_log`
/// turns an error into an event titled with the text, and the kbps in it split
/// one wedge into ~25 issues (PETAL-DESKTOP-48..58). The structured
/// `encoder-wedged` / `encoder-wedge-exhausted` events carry the signal; these
/// lines ride as breadcrumbs (#427).
fn encoder_wedge_not_wired_log_line(
    sample: EncoderOutputSample,
    step: EncoderRecoveryStep,
) -> (log::Level, String) {
    (
        log::Level::Warn,
        format!(
            "publisher: window-share encoder WEDGED -- 0 frames encoded while funded at {:.0}kbps for {} samples, and this publication has no recovery action wired ({} not requested) (#427)",
            sample.target_bitrate_bps / 1000.0,
            ENCODER_WEDGE_TRIGGER_SAMPLES,
            step.description(),
        ),
    )
}

fn encoder_wedge_exhausted_log_line(sample: EncoderOutputSample) -> (log::Level, String) {
    (
        log::Level::Warn,
        format!(
            "publisher: window-share encoder still produced 0 frames after {} recovery steps (funded at {:.0}kbps); this publication is publishing an empty track and no further recovery is attempted -- reopen the share to retry the encoder (#427)",
            ENCODER_WEDGE_MAX_RECOVERY_STEPS,
            sample.target_bitrate_bps / 1000.0,
        ),
    )
}

/// Sentry keeps the wedge as an event, not a warn breadcrumb (#427). Tests
/// observe the reports through a thread-local sink instead.
pub(crate) fn report_encoder_wedge(event: crate::logging::SentryDiagnosticEvent) {
    #[cfg(test)]
    ENCODER_WEDGE_REPORTS.with(|reports| reports.borrow_mut().push(event));
    #[cfg(not(test))]
    crate::logging::capture_sentry_diagnostic(event);
}

/// Drives the guard production builds for a publication carrying `recovery`
/// through `polls` wedged polls of the real observe -> decide -> report chain
/// and returns the steps it requested (tests only; reports land in the sink).
#[cfg(test)]
pub(crate) fn drive_wedged_publication_for_test(
    recovery: &EncoderWedgeRecovery,
    polls: u32,
) -> Vec<EncoderRecoveryStep> {
    let mut guard = EncoderWedgeGuard::for_publication(Some(recovery));
    let mut requested = Vec::new();
    let wedged = EncoderOutputSample {
        frames_pushed: 150,
        frames_encoded: 0,
        target_bitrate_bps: 3_000_000.0,
        frames_per_second: 0.0,
    };
    for _ in 0..polls {
        apply_encoder_wedge_guard_sample(
            &mut guard,
            wedged,
            &mut |step| {
                requested.push(step);
                true
            },
            &mut || false,
        );
    }
    requested
}

/// Drains this thread's `report_encoder_wedge` sink (tests only).
#[cfg(test)]
pub(crate) fn take_encoder_wedge_reports() -> Vec<crate::logging::SentryDiagnosticEvent> {
    ENCODER_WEDGE_REPORTS.with(|reports| std::mem::take(&mut *reports.borrow_mut()))
}

#[cfg(test)]
thread_local! {
    static ENCODER_WEDGE_REPORTS: std::cell::RefCell<Vec<crate::logging::SentryDiagnosticEvent>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The ladder's top rid's CURRENT configured `(max_bitrate, max_framerate)`,
/// computed fresh from live, authoritative state -- the exact same
/// computation `PublishedTrack::set_quality` uses to build its own updates,
/// so the guard and a normal quality switch can never disagree about what
/// "correct" looks like for this rid right now. `None` if the ladder's top
/// rid is missing from the computed layer list (should not happen; a defensive
/// guard against a future ladder/rid mismatch, not an expected runtime path).
fn current_top_rid_parameters(
    quality: ShareQuality,
    width: u32,
    height: u32,
    ladder: FullShareSimulcastLadder,
) -> Option<(String, u64, f64)> {
    let top_rid = ladder.top_rid();
    quality
        .layer_parameters(width, height, ladder)
        .into_iter()
        .find(|layer| layer.rid == top_rid)
        .map(|layer| (layer.rid, layer.max_bitrate, layer.max_framerate))
}

/// Periodic window-share encoder diagnostic (see its spawn site): every few
/// seconds, log each video simulcast layer's ACTUAL encoder output from
/// libwebrtc stats -- target bitrate, encoded resolution, fps, average QP,
/// and the quality-limitation reason. Receiver-side text fuzz at a 1:1
/// window is almost always the encoder being rate-limited/downscaled/
/// QP-limited on the HOST; these numbers make that visible instead of
/// inferred.
///
/// #907: also drives the top-rung starvation guard above off this exact same
/// poll -- one source of truth for "is this rung actually being funded,"
/// used for both the diagnostic log line (existing, per-sample, `info`) and
/// the guard's own state-change-triggered `warn` lines (new, NEVER
/// per-sample -- see #905, which is specifically about per-frame log floods).
/// `quality`/`published_width`/`published_height` are the SAME `Arc`-shared
/// state `PublishedTrack::set_quality` mutates, so the guard always compares
/// against (and restores) the CURRENT configured ceiling, never a stale one
/// from whenever this task started.
/// The selected candidate pair's congestion-controller estimate (bps) and
/// round-trip time (ms). `None` until a succeeded pair exists.
///
/// One source of truth for "what does WebRTC think the path can carry": both
/// the diagnostic probe and the startup-floor release act on it, and picking
/// the pair differently between them would let the floor outlive the estimate
/// that justified it.
fn selected_pair_estimate(stats: &[livekit::webrtc::stats::RtcStats]) -> Option<(f64, f64)> {
    stats
        .iter()
        .filter_map(|stat| match stat {
            livekit::webrtc::stats::RtcStats::CandidatePair(pair) => {
                let pair = &pair.candidate_pair;
                (pair.state == Some(livekit::webrtc::stats::IceCandidatePairState::Succeeded))
                    .then_some((
                        pair.nominated,
                        pair.available_outgoing_bitrate,
                        pair.current_round_trip_time,
                    ))
            }
            _ => None,
        })
        .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, bitrate_bps, rtt_s)| (bitrate_bps, rtt_s * 1000.0))
}

/// Hard cap on how long the startup allocation floor may stay pinned.
///
/// Backstop only, for a path that never shows loss or queueing: an unbounded
/// floor would stay pinned for the whole call, which is the exact failure
/// (allocator unable to back off) the startup-only design exists to avoid.
/// Deliberately far longer than the old 20s.
///
/// The old loop released on `estimate >= floor`, a condition the allocator
/// satisfies BY CONSTRUCTION -- it clamps the reported available bitrate up to the
/// floor -- so in practice the floor was released on the first poll (~1s) and the
/// good configuration never survived a normal launch. The floor is now held until
/// the path shows evidence it cannot take it, and this is only the final backstop
/// if that evidence never arrives.
const STARTUP_MIN_BITRATE_MAX_HOLD: std::time::Duration =
    std::time::Duration::from_secs(300);

/// Milliseconds of RTT above the first observation, sustained for
/// [`STARTUP_FLOOR_RTT_POLLS`], that count as "the floor is queueing the path".
const STARTUP_FLOOR_RTT_SLACK_MS: f64 = 50.0;
const STARTUP_FLOOR_RTT_POLLS: u32 = 2;
/// Consecutive polls carrying a retransmission before the floor is released.
/// Stray nacks are normal on a healthy link (0-8 per run across every arm here),
/// so this wants a run of them rather than one.
const STARTUP_FLOOR_LOSS_POLLS: u32 = 3;

/// How often to re-check the estimate while the floor is held.
const STARTUP_MIN_BITRATE_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Total retransmissions the sender has recorded across video streams.
///
/// `nack_count` is cumulative and lives on `OutboundRtp`, which is also how the
/// outbound diagnostic line reads it. `None` when no video outbound stat was
/// present at all, so a caller cannot mistake "no data" for "no loss".
fn outbound_nack_total(stats: &[livekit::webrtc::stats::RtcStats]) -> Option<u64> {
    let mut total = 0u64;
    let mut seen = false;
    for stat in stats {
        let livekit::webrtc::stats::RtcStats::OutboundRtp(outbound) = stat else {
            continue;
        };
        if outbound.stream.kind != "video" {
            continue;
        }
        total = total.saturating_add(u64::from(outbound.outbound.nack_count));
        seen = true;
    }
    seen.then_some(total)
}

/// Release a startup allocation floor once it has done its job.
///
/// The floor lifts the congestion controller off its conservative startup
/// estimate (measured: ~600 kbps for 10-35 s against a path sustaining
/// ~14 Mbps) so the pacer drains fast enough for the hardware encoder to stop
/// clamping QP at its ceiling. It is then cleared, so the controller regains its
/// full range for the rest of the call.
///
/// An "estimate has cleared the floor" check is deliberately NOT what releases
/// it: that would compare [`selected_pair_estimate`]'s
/// `available_outgoing_bitrate` against the floor, and the allocator clamps that
/// stat *up* to the floor, so `estimate >= floor` holds by construction and the
/// floor would be released on the first poll (~1 s) whatever it was set to. The
/// floor is instead held until the path shows evidence it cannot take it, with
/// [`STARTUP_MIN_BITRATE_MAX_HOLD`] as the backstop.
///
/// Every exit says why it left, at `warn`, because each one ends a decision that
/// would otherwise have stayed pinned.
async fn release_startup_min_bitrate(
    track: LocalVideoTrack,
    floor_bps: u64,
    cancel: CancellationToken,
    camera_coexistence: Option<(Arc<CameraShareCoexistence>, u64)>,
) {
    let started = std::time::Instant::now();
    // Evidence state. RTT baseline is the first observation, so the test is
    // "this path got slower under the floor", not "this path is slow".
    let mut baseline_rtt_ms: Option<f64> = None;
    let mut current_rtt_ms = 0.0_f64;
    let mut rtt_excess_polls = 0u32;
    let mut loss_polls = 0u32;
    let mut last_nacks: Option<u64> = None;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        if started.elapsed() >= STARTUP_MIN_BITRATE_MAX_HOLD {
            log::warn!(
                "publisher: window-share min bitrate floor={floor_bps}bps held for {}s with no loss or queueing evidence; releasing on the backstop",
                STARTUP_MIN_BITRATE_MAX_HOLD.as_secs()
            );
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(STARTUP_MIN_BITRATE_POLL) => {},
        }
        let stats = match track.get_stats().await {
            Ok(stats) => stats,
            Err(_) => continue,
        };
        // Evidence 1: the path is losing packets it has to retransmit. A floor
        // that causes loss is overcommitting, whatever the queue looks like.
        if let Some(nacks) = outbound_nack_total(&stats) {
            if let Some(previous) = last_nacks {
                if nacks > previous {
                    loss_polls = loss_polls.saturating_add(1);
                } else {
                    loss_polls = 0;
                }
            }
            last_nacks = Some(nacks);
        }
        // Evidence 2: the floor is building a queue on the path. This is the
        // signal the old estimate check could never see, because the allocator
        // reports the estimate clamped up to the floor itself.
        let rtt_ms = selected_pair_estimate(&stats).map(|(_, rtt_ms)| rtt_ms);
        if let Some(rtt_ms) = rtt_ms {
            current_rtt_ms = rtt_ms;
            let baseline = *baseline_rtt_ms.get_or_insert(rtt_ms);
            if rtt_ms > baseline + STARTUP_FLOOR_RTT_SLACK_MS {
                rtt_excess_polls = rtt_excess_polls.saturating_add(1);
            } else {
                rtt_excess_polls = 0;
            }
        }
        if loss_polls >= STARTUP_FLOOR_LOSS_POLLS {
            log::warn!(
                "publisher: window-share min bitrate floor={floor_bps}bps released after {}ms: {} consecutive polls carried retransmissions, so the floor was overcommitting the path",
                started.elapsed().as_millis(),
                loss_polls
            );
            break;
        }
        if rtt_excess_polls >= STARTUP_FLOOR_RTT_POLLS {
            log::warn!(
                "publisher: window-share min bitrate floor={floor_bps}bps released after {}ms: rtt={current_rtt_ms:.0}ms against a {:.0}ms baseline, so the floor was queueing the path",
                started.elapsed().as_millis(),
                baseline_rtt_ms.unwrap_or(0.0)
            );
            break;
        }
    }
    let clear_result = if let Some((coexistence, camera_id)) = camera_coexistence {
        // `apply_lock` and the FFI below both block, so run them on the
        // blocking pool rather than this async task.
        let track = track.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let _apply = coexistence.apply_lock.lock_unpoisoned();
            if !coexistence.can_release_startup_floor(camera_id) {
                return None;
            }
            Some(track.clear_publishing_min_bitrate())
        })
        .await;
        match joined {
            Ok(Some(result)) => result,
            Ok(None) => {
                log::info!(
                    "publisher: skipping camera startup allocation floor release (share-live coexistence active or camera superseded)"
                );
                return;
            }
            Err(error) => {
                log::warn!(
                    "publisher: camera startup allocation floor release task failed: {error}"
                );
                return;
            }
        }
    } else {
        track.clear_publishing_min_bitrate()
    };
    match clear_result {
        Ok(true) => {
            log::info!("publisher: window-share allocation floor cleared; congestion controller has full range")
        }
        Ok(false) => log::info!("publisher: window-share allocation floor was already clear"),
        Err(error) => {
            log::warn!("publisher: failed to clear the window-share allocation floor: {error}")
        }
    }
}

async fn log_window_share_encoder_stats(
    track: LocalVideoTrack,
    frames_pushed: Arc<std::sync::atomic::AtomicU64>,
    quality: Arc<Mutex<ShareQuality>>,
    published_width: Arc<std::sync::atomic::AtomicU32>,
    published_height: Arc<std::sync::atomic::AtomicU32>,
    ladder: FullShareSimulcastLadder,
    encoder_wedge_recovery: Option<EncoderWedgeRecovery>,
    cancel: CancellationToken,
) {
    let mut guard: Option<RungStarvationGuard> = None;
    // #427: rides the same poll as the guard above -- one source of truth for
    // "the encoder produced nothing while it was funded". The budget is
    // inherited from the share, so a publication created BY a recovery starts
    // where the previous one stopped instead of resetting the escalation.
    let mut wedge_guard = EncoderWedgeGuard::for_publication(encoder_wedge_recovery.as_ref());
    let mut guard_initialized = false;
    // Throttled warning for a repeatedly-failing `get_stats()` call (#907
    // review finding 8: silently ignoring every error left this diagnostic
    // -- and the starvation guard riding on it -- blind with no trace at
    // all). Logged at most once per throttle window, not per poll.
    let mut last_stats_error_logged: Option<std::time::Instant> = None;
    const STATS_ERROR_LOG_THROTTLE: std::time::Duration = std::time::Duration::from_secs(60);
    // Cumulative outbound counters, kept across polls so the diagnostic below
    // reports per-interval deltas rather than ever-growing totals.
    #[derive(Default, Clone, Copy)]
    struct OutboundTotals {
        packets_sent: u64,
        bytes_sent: u64,
        frames_sent: u64,
        frames_encoded: u64,
        key_frames_encoded: u64,
        qp_sum: u64,
        pli: u64,
        nack: u64,
        send_delay_s: f64,
    }
    let mut wire_prev: Option<(std::time::Instant, OutboundTotals)> = None;
    let mut pushed_prev: u64 = frames_pushed.load(std::sync::atomic::Ordering::Relaxed);
    // #408: the SID this poll last published a lower-rung verdict under, so
    // the verdict is withdrawn when the poll ends (unpublish/republish).
    let mut reported_lower_rungs_sid: Option<String> = None;
    loop {
        // A publication that no longer exists must not keep polling: the guard
        // riding on this poll has nothing left to observe, and libwebrtc would
        // be asked for RTP parameters of a retired SSRC.
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {},
        }
        let stats = tokio::select! {
            _ = cancel.cancelled() => break,
            result = track.get_stats() => match result {
                Ok(stats) => stats,
                Err(error) => {
                    let should_log = last_stats_error_logged
                        .is_none_or(|last| last.elapsed() >= STATS_ERROR_LOG_THROTTLE);
                    if should_log {
                        last_stats_error_logged = Some(std::time::Instant::now());
                        log::warn!(
                            "publisher: window-share encoder stats poll failed for '{}': {error:?} (throttled to once per {}s; the #907 starvation guard riding on this poll cannot observe funding while this persists)",
                            track.name(),
                            STATS_ERROR_LOG_THROTTLE.as_secs()
                        );
                    }
                    continue;
                }
            }
        };
        if !guard_initialized {
            guard_initialized = true;
            let layer_count = track.publishing_layer_parameters().len();
            guard = RungStarvationGuard::for_rid(ladder.top_rid(), layer_count);
        }
        // Fresh every poll -- see the module doc comment above for why a
        // one-time snapshot is exactly the bug an earlier version of this
        // guard had.
        let current_quality = *quality
            .lock()
            .expect("published track quality mutex poisoned");
        let current_width = published_width.load(std::sync::atomic::Ordering::Relaxed);
        let current_height = published_height.load(std::sync::atomic::Ordering::Relaxed);
        let current_top =
            current_top_rid_parameters(current_quality, current_width, current_height, ladder);

        // The congestion controller's OWN estimate, so a slow startup ramp can
        // be attributed to the estimate rather than inferred from the encoder.
        // Only ever read on the diagnostic path.
        // #107: collect EVERY video rung's sample from this one poll BEFORE
        // deciding anything. The guard's premise is about the OTHER rungs,
        // so it cannot be checked from inside a per-rid loop.
        // Encoder/wire telemetry for this poll. Every field below was already in
        // `get_stats()` and read by nobody, and each one answers a question this
        // hunt has had to infer so far: `key_frames_encoded` gives the encoder's
        // keyframe period (a periodic large keyframe IS a periodic packet burst,
        // and at 30fps a GOP of 34-35 frames is the reported ~1.15s period),
        // `qp_sum` gives the mean QP (the metric this module's own comments
        // measure QP-clamping with), and `total_packet_send_delay` is the
        // pacer's send queue -- the mechanism already documented here once, as
        // "the surplus became send queue (measured: 1773 ms) ... and the share
        // stuttered". Sampled at the poll cadence so a periodic excursion shows
        // up as a periodic excursion rather than being averaged away.
        let mut totals = OutboundTotals::default();
        let mut enc_fps = 0.0_f64;
        let mut target_bps = 0.0_f64;
        let mut limitation = None;
        let mut seen_video = false;
        let mut samples: Vec<RungSample> = Vec::new();
        for stat in &stats {
            let livekit::webrtc::stats::RtcStats::OutboundRtp(outbound) = stat else {
                continue;
            };
            if outbound.stream.kind != "video" {
                continue;
            }
            // Accumulate BEFORE the guard check below: the guard only wants the
            // rungs, but these counters are per-stream and must not be skipped.
            totals.packets_sent += outbound.sent.packets_sent;
            totals.bytes_sent += outbound.sent.bytes_sent;
            totals.frames_sent += u64::from(outbound.outbound.frames_sent);
            totals.frames_encoded += u64::from(outbound.outbound.frames_encoded);
            totals.key_frames_encoded += u64::from(outbound.outbound.key_frames_encoded);
            totals.qp_sum += outbound.outbound.qp_sum;
            totals.pli += u64::from(outbound.outbound.pli_count);
            totals.nack += u64::from(outbound.outbound.nack_count);
            totals.send_delay_s += outbound.outbound.total_packet_send_delay;
            if !seen_video {
                // Gauges, not counters, and borrowed so the enum's traits don't
                // matter. A Windows window share publishes one non-simulcast
                // encoding, so the first video stream IS the only one.
                seen_video = true;
                enc_fps = outbound.outbound.frames_per_second;
                target_bps = outbound.outbound.target_bitrate;
                limitation = Some(&outbound.outbound.quality_limitation_reason);
            }
            let o = &outbound.outbound;
            if guard.is_none() {
                continue;
            }
            samples.push(RungSample {
                rid: o.rid.clone(),
                target_bitrate_bps: o.target_bitrate,
                frames_per_second: o.frames_per_second,
            });
        }
        // The bitrate estimate the allocator is working from, and the path's RTT.
        // Both are already in this poll. `rtt_ms` is what tells a genuine path
        // limit apart from the controller under-reading itself: if RTT climbs
        // with the allocation then the link is really queueing, so the estimator
        // backing off is honest and a held floor would be bufferbloat; if RTT
        // stays flat while the estimate swings, the controller is oscillating on
        // its own and holding the allocation up is the right response.
        let (bwe_kbps, rtt_ms) = match selected_pair_estimate(&stats) {
            Some((bps, rtt)) => (bps / 1000.0, rtt),
            None => (0.0, 0.0),
        };

        if let Some((prev_at, prev)) = wire_prev.replace((std::time::Instant::now(), totals)) {
            let elapsed_s = prev_at.elapsed().as_secs_f64().max(0.001);
            let d_bytes = totals.bytes_sent.saturating_sub(prev.bytes_sent);
            let d_packets = totals.packets_sent.saturating_sub(prev.packets_sent);
            let d_encoded = totals.frames_encoded.saturating_sub(prev.frames_encoded);
            let d_sent = totals.frames_sent.saturating_sub(prev.frames_sent);
            let d_keyframes = totals
                .key_frames_encoded
                .saturating_sub(prev.key_frames_encoded);
            let d_qp = totals.qp_sum.saturating_sub(prev.qp_sum);
            let d_send_delay_s = (totals.send_delay_s - prev.send_delay_s).max(0.0);
            // #427: the wedge decision is taken from THIS interval's encoder
            // output (`d_encoded`), before any log line: a zero delta on a
            // funded stream is "the encoder produced nothing", which the
            // delivered-fps gauge alone cannot distinguish from a transport
            // stall caused by a healthy, throttled encoder.
            let mut request_recovery = |step: EncoderRecoveryStep| match encoder_wedge_recovery
                .as_ref()
            {
                Some(recovery) => {
                    recovery.request(step);
                    true
                }
                None => false,
            };
            let sample = encoder_output_sample_for_poll(
                frames_pushed.load(std::sync::atomic::Ordering::Relaxed),
                &mut pushed_prev,
                d_encoded,
                target_bps,
                enc_fps,
            );
            let mut request_hardware_probe = || {
                match encoder_wedge_recovery
                    .as_ref()
                    .and_then(|recovery| recovery.hardware_probe.as_ref())
                {
                    Some(probe) => {
                        probe();
                        true
                    }
                    None => false,
                }
            };
            apply_encoder_wedge_guard_sample(
                &mut wedge_guard,
                sample,
                &mut request_recovery,
                &mut request_hardware_probe,
            );
            log::debug!(
                "publisher: outbound enc_fps={:.1} frames_encoded={} keyframes={} gop_frames={:.1} avg_qp={:.1} sent_kbps={:.0} frames_sent={} packets={} mean_send_delay_ms={:.2} send_delay_growth_ms={:.1} pli={} nack={} limitation={:?} target_kbps={:.0} bwe_kbps={:.0} rtt_ms={:.2} frames_pushed={}",
                enc_fps,
                d_encoded,
                d_keyframes,
                if d_keyframes > 0 {
                    d_encoded as f64 / d_keyframes as f64
                } else {
                    0.0
                },
                if d_encoded > 0 {
                    d_qp as f64 / d_encoded as f64
                } else {
                    0.0
                },
                d_bytes as f64 * 8.0 / 1000.0 / elapsed_s,
                d_sent,
                d_packets,
                if d_packets > 0 {
                    d_send_delay_s * 1000.0 / d_packets as f64
                } else {
                    0.0
                },
                d_send_delay_s * 1000.0,
                totals.pli.saturating_sub(prev.pli),
                totals.nack.saturating_sub(prev.nack),
                limitation,
                target_bps / 1000.0,
                bwe_kbps,
                rtt_ms,
                sample.frames_pushed,
            );
        }

        let Some(guard) = guard.as_mut() else { continue };
        // #408: tell receivers whether a LOW fallback would land on anything.
        // Same poll, same summary the guard below reads for its own premise.
        let sid = track.sid().to_string();
        if let Some(report) = lower_rungs_report(&samples, &guard.rid) {
            crate::pipeline_stats::record_local_lower_rungs(&sid, report);
            reported_lower_rungs_sid = Some(sid);
        }
        let mut apply = |rid: &str, max_bitrate: u64, max_framerate: f64| {
            format!(
                "{:?}",
                track.set_publishing_layer_parameters(&[
                    livekit::prelude::PublishingLayerParameters {
                        rid: rid.to_string(),
                        max_bitrate,
                        max_framerate,
                    },
                ])
            )
        };
        apply_rung_starvation_guard_sample(guard, &samples, current_top.as_ref(), &mut apply);
    }
    if let Some(sid) = reported_lower_rungs_sid {
        crate::pipeline_stats::clear_local_lower_rungs(&sid);
    }
}

/// #408: the lower-rung verdict this poll publishes to receivers, or `None`
/// when the poll saw no rung other than the guarded top one (nothing to
/// report: a missing lower rung is "unknown", never "not delivering", so a
/// half-read poll cannot suppress a receiver's fallback).
fn lower_rungs_report(
    samples: &[RungSample],
    guarded_rid: &str,
) -> Option<crate::pipeline_stats::LowerRungsReport> {
    if !samples.iter().any(|sample| sample.rid != guarded_rid) {
        return None;
    }
    let activity = lower_rung_activity(samples, guarded_rid);
    Some(crate::pipeline_stats::LowerRungsReport {
        funded: activity.funded,
        delivering: activity.delivering,
    })
}

/// Effect-injected form of [`log_encoder_once`]. Production and tests both
/// drive this same observation -> warning -> optional recovery chain; tests
/// substitute only the libwebrtc stats poll and clock.
async fn log_encoder_once_with<Observe, ObserveFuture, Wait, WaitFuture>(
    track_name: &str,
    mut observe: Observe,
    mut wait: Wait,
    origin: EncoderPublishOrigin,
    recovery: Option<PostWakeEncoderFallbackRecovery>,
) where
    Observe: FnMut() -> ObserveFuture,
    ObserveFuture: Future<Output = Option<EncoderObservation>>,
    Wait: FnMut() -> WaitFuture,
    WaitFuture: Future<Output = ()>,
{
    for _ in 0..20 {
        wait().await;
        let Some(observation) = observe().await else {
            continue;
        };
        log::info!(
            "CONFIRMED encoder_implementation = '{}' (power_efficient={}, h264_profile_level_id={}, sdp_fmtp_line='{}')",
            observation.implementation,
            observation.power_efficient,
            observation.h264_profile,
            observation.h264_fmtp,
        );
        if encoder_looks_software(&observation.implementation, observation.power_efficient) {
            if claim_software_encoder_warning() {
                log::warn!(
                    "software encoder suspected: encoder_implementation='{}' power_efficient={}; reduced performance is expected until quality step-down is measured",
                    observation.implementation,
                    observation.power_efficient,
                );
            }
            if origin == EncoderPublishOrigin::PostWakeRestart {
                let Some(recovery) = recovery else {
                    log::error!(
                        "publisher: post-wake track '{track_name}' has no encoder recovery action"
                    );
                    return;
                };
                log::warn!(
                    "publisher: post-wake track '{track_name}' selected a software encoder; scheduling one delayed hardware-encoder republish attempt"
                );
                recovery.run().await;
            }
        }
        return;
    }
    log::warn!("Never observed a video encoder_implementation in stats after 10s");
}

/// Keep one compact camera encoder sample for correlating browser freezes with
/// sender output. The old sample dumped every sender parameter and RTP
/// counter; those details belong in an on-demand stats capture, not normal
/// logs.
async fn log_camera_encoder_stats(track: LocalVideoTrack, cancel: CancellationToken) {
    let mut last_error: Option<std::time::Instant> = None;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {},
        }
        let stats = tokio::select! {
            _ = cancel.cancelled() => break,
            result = track.get_stats() => match result {
                Ok(stats) => stats,
                Err(error) => {
                    if last_error.is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(60)) {
                        last_error = Some(std::time::Instant::now());
                        log::warn!("publisher: camera encoder stats poll failed for '{}': {error:?}", track.name());
                    }
                    continue;
                }
            }
        };
        for stat in stats {
            let livekit::webrtc::stats::RtcStats::OutboundRtp(outbound) = stat else {
                continue;
            };
            if outbound.stream.kind != "video" {
                continue;
            }
            let o = outbound.outbound;
            log::debug!(
                "publisher: camera encoder rid={} encoded_fps={:.1} frames_encoded={} frames_sent={} keyframes={} target_kbps={:.0} limitation={:?} packets_sent={} bytes_sent={} retransmitted_packets={} nack={} pli={} fir={}",
                o.rid,
                o.frames_per_second,
                o.frames_encoded,
                o.frames_sent,
                o.key_frames_encoded,
                o.target_bitrate / 1000.0,
                o.quality_limitation_reason,
                outbound.sent.packets_sent,
                outbound.sent.bytes_sent,
                o.retransmitted_packets_sent,
                o.nack_count,
                o.pli_count,
                o.fir_count,
            );
        }
    }
}

fn claim_software_encoder_warning() -> bool {
    !SOFTWARE_ENCODER_WARNED.swap(true, Ordering::SeqCst)
}

fn codec_fmtp_for_id(stats: &[livekit::webrtc::stats::RtcStats], codec_id: &str) -> Option<String> {
    if codec_id.is_empty() {
        return None;
    }

    stats.iter().find_map(|stat| match stat {
        livekit::webrtc::stats::RtcStats::Codec(codec) if codec.rtc.id == codec_id => {
            Some(codec.codec.sdp_fmtp_line.clone())
        }
        _ => None,
    })
}

fn h264_profile_level_id_from_fmtp(sdp_fmtp_line: &str) -> Option<&str> {
    sdp_fmtp_line.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        key.eq_ignore_ascii_case("profile-level-id")
            .then_some(value.trim())
    })
}

pub(crate) fn encoder_looks_software(implementation: &str, power_efficient: bool) -> bool {
    let normalized = implementation.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    // Hardware encoder markers. VideoToolbox is the macOS indicator; on
    // Windows the Media Foundation encoder reports itself as
    // "MF H264 Encoder (hardware)" (see vendor/webrtc-sys/src/mf/). Treat
    // any explicit "hardware" marker like VideoToolbox so the diagnostics
    // "software encoder suspected" heuristic does not false-positive on the
    // MF hardware path.
    let indicates_videotoolbox = normalized.contains("videotoolbox");
    let indicates_hardware = normalized.contains("hardware")
        || normalized.contains("nvenc")
        || normalized.contains("amf")
        || normalized.contains("qsv")
        || normalized.contains("vaapi")
        || normalized.contains("v4l2");
    let explicitly_software = normalized.contains("software")
        || normalized.contains("openh264")
        || normalized.contains("libx264")
        || normalized.contains("libaom");
    explicitly_software || (!indicates_videotoolbox && !indicates_hardware) || !power_efficient
}

#[cfg(test)]
mod tests {

    #[test]
    fn remote_control_permission_defaults_to_allowed_when_the_key_is_absent() {
        // A sharer that predates the key must keep working: absence is
        // ALLOWED, never denied, or every old peer loses its Control button.
        assert!(shared_window_remote_control_allowed_from_metadata(
            r#"{"petalWindowScales":{"7":2.0}}"#,
            7
        ));
        // Malformed / non-JSON / wrong value types all fail OPEN too -- this
        // is an affordance hint, not the authorization (that is host-side).
        for metadata in [
            "",
            "not json",
            "[]",
            r#"{"petalWindowRemoteControl":"nope"}"#,
        ] {
            assert!(
                shared_window_remote_control_allowed_from_metadata(metadata, 7),
                "{metadata:?} must not be read as a denial"
            );
        }
        assert!(shared_window_remote_control_allowed_from_metadata(
            r#"{"petalWindowRemoteControl":{"9":false}}"#,
            7
        ));
    }

    #[test]
    fn remote_control_permission_honors_an_explicit_denial() {
        assert!(!shared_window_remote_control_allowed_from_metadata(
            r#"{"petalWindowRemoteControl":{"7":false}}"#,
            7
        ));
    }

    #[test]
    fn sharer_client_defaults_to_native_when_the_key_is_absent() {
        // This crate never writes the key -- absence must mean native, not
        // "unknown". Every sharer that predates this key IS native.
        for metadata in [
            "",
            "not json",
            "[]",
            r#"{"petalWindowScales":{"7":2.0}}"#,
            r#"{"petalSharerClient":"desktop"}"#,
            r#"{"petalSharerClient":123}"#,
        ] {
            assert_eq!(
                shared_window_sharer_client_from_metadata(metadata),
                SharerClientKind::Native,
                "{metadata:?} must default to Native"
            );
        }
    }

    #[test]
    fn sharer_client_recognizes_the_web_harness_marker() {
        assert_eq!(
            shared_window_sharer_client_from_metadata(r#"{"petalSharerClient":"web"}"#),
            SharerClientKind::Web
        );
    }

    #[test]
    fn only_denials_reach_the_wire() {
        // Encoding every "allowed" entry would bloat metadata and, worse,
        // make absence ambiguous. Allowed windows must leave no trace.
        let mut metadata = ShareMetadata::default();
        metadata.remote_control_allowed.insert(7, true);
        let encoded = encode_window_metadata(&metadata);
        assert!(
            !encoded.contains(PETAL_WINDOW_REMOTE_CONTROL_METADATA_KEY),
            "an allowed window must not emit the key at all: {encoded}"
        );
        assert!(shared_window_remote_control_allowed_from_metadata(
            &encoded, 7
        ));

        metadata.remote_control_allowed.insert(9, false);
        let encoded = encode_window_metadata(&metadata);
        assert!(!shared_window_remote_control_allowed_from_metadata(
            &encoded, 9
        ));
        assert!(
            shared_window_remote_control_allowed_from_metadata(&encoded, 7),
            "the allowed window must stay allowed alongside a denied one"
        );
    }

    #[test]
    fn stopping_a_share_clears_its_remote_control_entry() {
        // Otherwise a denial outlives the share and silently suppresses the
        // Control button on the NEXT share that reuses the window id.
        let mut metadata = ShareMetadata::default();
        metadata.generations.insert(7, 42);
        metadata.remote_control_allowed.insert(7, false);
        assert!(clear_share_metadata_for_generation(&mut metadata, 7, 42));
        assert!(!metadata.remote_control_allowed.contains_key(&7));
        assert!(shared_window_remote_control_allowed_from_metadata(
            &encode_window_metadata(&metadata),
            7
        ));
    }

    #[test]
    fn stage_shared_window_url_ignores_a_stale_generation() {
        let mut metadata = ShareMetadata::default();
        metadata.generations.insert(7, 42);
        assert!(!stage_shared_window_url(
            &mut metadata,
            7,
            41,
            Some("https://example.com/page".to_string())
        ));
        assert!(
            !metadata.urls.contains_key(&7),
            "a stale generation must not write the url"
        );
    }

    #[test]
    fn stage_shared_window_url_updates_a_matching_generation() {
        let mut metadata = ShareMetadata::default();
        metadata.generations.insert(7, 42);
        assert!(stage_shared_window_url(
            &mut metadata,
            7,
            42,
            Some("https://example.com/page?token=secret".to_string())
        ));
        // Privacy-minimized the same way the existing url setters are.
        assert_eq!(
            metadata.urls.get(&7).map(String::as_str),
            Some("https://example.com/page")
        );
    }

    #[test]
    fn stage_shared_window_url_none_removes_it() {
        let mut metadata = ShareMetadata::default();
        metadata.generations.insert(7, 42);
        metadata
            .urls
            .insert(7, "https://example.com/page".to_string());
        assert!(stage_shared_window_url(&mut metadata, 7, 42, None));
        assert!(!metadata.urls.contains_key(&7));
    }

    use super::*;

    /// Serializes the two tests below, which both drive a process-wide latch
    /// and an environment-sensitive observation. A permit rather than a mutex
    /// guard: the serialization is deliberately held across the test's awaits,
    /// which a lock guard is not allowed to be.
    static ENCODER_WARNING_TEST_LOCK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

    fn software_encoder_observation() -> EncoderObservation {
        EncoderObservation {
            implementation: "OpenH264".to_string(),
            power_efficient: false,
            h264_profile: "64001f".to_string(),
            h264_fmtp: "profile-level-id=64001f".to_string(),
        }
    }

    #[tokio::test]
    async fn post_wake_software_encoder_observation_triggers_one_bounded_republish() {
        let _test_permit = ENCODER_WARNING_TEST_LOCK
            .acquire()
            .await
            .expect("serializing test semaphore is never closed");
        SOFTWARE_ENCODER_WARNED.store(false, Ordering::SeqCst);
        let republish_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_recovery = republish_attempts.clone();
        let recovery = PostWakeEncoderFallbackRecovery::new(std::time::Duration::ZERO, move || {
            Box::pin(async move {
                attempts_for_recovery.fetch_add(1, Ordering::SeqCst);
            })
        });

        log_encoder_once_with(
            "petal-window-769",
            || async { Some(software_encoder_observation()) },
            || async {},
            EncoderPublishOrigin::PostWakeRestart,
            Some(recovery),
        )
        .await;
        assert_eq!(republish_attempts.load(Ordering::SeqCst), 1);
        assert!(SOFTWARE_ENCODER_WARNED.load(Ordering::SeqCst));

        // The replacement publication is deliberately ordinary. Even if it
        // also reports OpenH264, it cannot schedule another recovery and the
        // process-wide warning latch remains claimed rather than duplicating.
        let attempts_for_scope_guard = republish_attempts.clone();
        let forbidden_recovery =
            PostWakeEncoderFallbackRecovery::new(std::time::Duration::ZERO, move || {
                Box::pin(async move {
                    attempts_for_scope_guard.fetch_add(1, Ordering::SeqCst);
                })
            });
        log_encoder_once_with(
            "petal-window-769-retry",
            || async { Some(software_encoder_observation()) },
            || async {},
            EncoderPublishOrigin::Ordinary,
            Some(forbidden_recovery),
        )
        .await;
        assert_eq!(republish_attempts.load(Ordering::SeqCst), 1);
        assert!(
            !claim_software_encoder_warning(),
            "the existing software-encoder warning must remain globally one-shot"
        );
        SOFTWARE_ENCODER_WARNED.store(false, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn ordinary_software_encoder_observation_does_not_trigger_republish() {
        let _test_permit = ENCODER_WARNING_TEST_LOCK
            .acquire()
            .await
            .expect("serializing test semaphore is never closed");
        SOFTWARE_ENCODER_WARNED.store(false, Ordering::SeqCst);
        let republish_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_scope_guard = republish_attempts.clone();
        let forbidden_recovery =
            PostWakeEncoderFallbackRecovery::new(std::time::Duration::ZERO, move || {
                Box::pin(async move {
                    attempts_for_scope_guard.fetch_add(1, Ordering::SeqCst);
                })
            });

        log_encoder_once_with(
            "petal-window-ordinary",
            || async { Some(software_encoder_observation()) },
            || async {},
            EncoderPublishOrigin::Ordinary,
            Some(forbidden_recovery),
        )
        .await;

        assert_eq!(republish_attempts.load(Ordering::SeqCst), 0);
        assert!(SOFTWARE_ENCODER_WARNED.load(Ordering::SeqCst));
        SOFTWARE_ENCODER_WARNED.store(false, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn connect_time_fanout_preserves_event_order_for_both_consumers() {
        let (source_tx, source_rx) = tokio::sync::mpsc::unbounded_channel();
        let (compositor_tx, mut compositor_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resilience_tx, mut resilience_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(fanout_connect_events(
            source_rx,
            compositor_tx,
            resilience_tx,
            None,
            None,
        ));

        source_tx.send(livekit::RoomEvent::Reconnecting).unwrap();
        source_tx.send(livekit::RoomEvent::Reconnected).unwrap();
        drop(source_tx);

        assert!(matches!(
            compositor_rx.recv().await,
            Some(livekit::RoomEvent::Reconnecting)
        ));
        assert!(matches!(
            compositor_rx.recv().await,
            Some(livekit::RoomEvent::Reconnected)
        ));
        assert!(matches!(
            resilience_rx.recv().await,
            Some(livekit::RoomEvent::Reconnecting)
        ));
        assert!(matches!(
            resilience_rx.recv().await,
            Some(livekit::RoomEvent::Reconnected)
        ));
        task.await
            .expect("fanout exits after its connect receiver closes");
        assert!(compositor_rx.recv().await.is_none());
        assert!(resilience_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn connect_time_fanout_drops_aborted_consumer_without_starving_survivor() {
        let (source_tx, source_rx) = tokio::sync::mpsc::unbounded_channel();
        let (compositor_tx, compositor_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resilience_tx, mut resilience_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(fanout_connect_events(
            source_rx,
            compositor_tx,
            resilience_tx,
            None,
            None,
        ));

        drop(compositor_rx);
        source_tx.send(livekit::RoomEvent::Reconnecting).unwrap();
        assert!(matches!(
            resilience_rx.recv().await,
            Some(livekit::RoomEvent::Reconnecting)
        ));
        drop(resilience_rx);
        source_tx.send(livekit::RoomEvent::Reconnected).unwrap();
        task.await
            .expect("fanout exits once both consumers are dropped");
    }

    #[tokio::test]
    async fn connect_time_fanout_exits_when_consumers_close_while_source_is_idle() {
        let (_source_tx, source_rx) = tokio::sync::mpsc::unbounded_channel();
        let (compositor_tx, compositor_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resilience_tx, resilience_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(fanout_connect_events(
            source_rx,
            compositor_tx,
            resilience_tx,
            None,
            None,
        ));

        drop(compositor_rx);
        drop(resilience_rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("idle source must not keep an unconsumed fanout alive")
            .expect("fanout exits cleanly once both consumers close");
    }

    #[test]
    fn native_zero_copy_latch_recovers_after_a_backed_off_reprobe() {
        let mut latch = NativeZeroCopyLatch::new();
        let started = std::time::Instant::now();
        let slow_frame = std::time::Duration::from_millis(51);

        // Three slow frames within the one-second window disable native publish; a
        // single startup hiccup (or even two) must keep using zero-copy.
        assert_eq!(
            latch.record_native_capture(started, slow_frame),
            NativeZeroCopyTransition::None
        );
        assert_eq!(
            latch.record_native_capture(
                started + std::time::Duration::from_millis(100),
                std::time::Duration::from_millis(10),
            ),
            NativeZeroCopyTransition::None
        );
        assert_eq!(
            latch
                .record_native_capture(started + std::time::Duration::from_millis(200), slow_frame),
            NativeZeroCopyTransition::None
        );
        let disabled_at = started + std::time::Duration::from_millis(400);
        assert_eq!(
            latch.record_native_capture(disabled_at, slow_frame),
            NativeZeroCopyTransition::Disabled {
                fallback_for: NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF,
            }
        );
        assert!(!latch.native_attempt_due(
            disabled_at + NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF
                - std::time::Duration::from_millis(1)
        ));

        // Consecutive slow re-probes double the backoff only to its cap, then a
        // fast re-probe restores zero-copy instead of leaving CPU conversion on forever.
        let first_reprobe_at = disabled_at + NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF;
        assert!(latch.native_attempt_due(first_reprobe_at));
        assert_eq!(
            latch.record_native_capture(first_reprobe_at, slow_frame),
            NativeZeroCopyTransition::ReprobeStillSlow {
                fallback_for: NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF.saturating_mul(2),
            }
        );
        let second_reprobe_at =
            first_reprobe_at + NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF.saturating_mul(2);
        assert_eq!(
            latch.record_native_capture(second_reprobe_at, slow_frame),
            NativeZeroCopyTransition::ReprobeStillSlow {
                fallback_for: NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF.saturating_mul(4),
            }
        );
        let third_reprobe_at =
            second_reprobe_at + NATIVE_ZERO_COPY_REPROBE_INITIAL_BACKOFF.saturating_mul(4);
        assert_eq!(
            latch.record_native_capture(third_reprobe_at, slow_frame),
            NativeZeroCopyTransition::ReprobeStillSlow {
                fallback_for: NATIVE_ZERO_COPY_REPROBE_MAX_BACKOFF,
            }
        );
        let recovered_at = third_reprobe_at + NATIVE_ZERO_COPY_REPROBE_MAX_BACKOFF;
        assert!(latch.native_attempt_due(recovered_at));
        assert_eq!(
            latch.record_native_capture(recovered_at, std::time::Duration::from_millis(10)),
            NativeZeroCopyTransition::Reenabled
        );
        assert!(latch.native_attempt_due(recovered_at));
    }

    #[test]
    fn encoder_classifier_accepts_hardware_videotoolbox_strings() {
        assert!(!encoder_looks_software("VideoToolbox", true));
        assert!(!encoder_looks_software(
            "SimulcastEncoderAdapter (VideoToolbox, VideoToolbox)",
            true
        ));
    }

    #[test]
    fn encoder_classifier_flags_missing_or_non_power_efficient_hardware() {
        assert!(!encoder_looks_software("", false));
        assert!(encoder_looks_software("OpenH264", false));
        assert!(encoder_looks_software("libx264", false));
        assert!(encoder_looks_software("libaom", false));
        assert!(encoder_looks_software("VideoToolbox", false));
        assert!(encoder_looks_software("VideoToolbox Software", true));
    }

    #[test]
    fn encoder_classifier_accepts_mf_hardware_encoder() {
        assert!(!encoder_looks_software(
            "SimulcastEncoderAdapter (MF H264 Encoder (hardware))",
            true
        ));
        // A hardware-named encoder that reports non-power-efficient is still
        // treated as suspect (consistent with the VideoToolbox heuristic).
        assert!(encoder_looks_software(
            "SimulcastEncoderAdapter (MF H264 Encoder (hardware))",
            false
        ));
    }

    #[test]
    fn h264_high_preference_keeps_constrained_baseline_fallback() {
        use livekit::webrtc::rtp_parameters::RtpCodecCapability;

        fn h264(profile_level_id: &str) -> RtpCodecCapability {
            RtpCodecCapability {
                channels: None,
                clock_rate: Some(90_000),
                mime_type: "video/H264".to_string(),
                sdp_fmtp_line: Some(format!(
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile_level_id}"
                )),
            }
        }

        let baseline = h264("42e01f");
        let high = h264("640c1f");
        let vp8 = RtpCodecCapability {
            channels: None,
            clock_rate: Some(90_000),
            mime_type: "video/VP8".to_string(),
            sdp_fmtp_line: None,
        };

        let high_first = livekit::options::preferred_video_codecs(
            vec![baseline.clone(), vp8, high.clone()],
            VideoCodec::H264,
            H264ProfilePreference::HighFirst,
        );
        let high_first_profiles: Vec<_> = high_first
            .iter()
            .map(|codec| {
                h264_profile_level_id_from_fmtp(codec.sdp_fmtp_line.as_deref().unwrap()).unwrap()
            })
            .collect();
        assert_eq!(high_first_profiles, vec!["640c1f", "42e01f"]);

        let baseline_first = livekit::options::preferred_video_codecs(
            vec![high, baseline],
            VideoCodec::H264,
            H264ProfilePreference::ConstrainedBaselineFirst,
        );
        let baseline_first_profiles: Vec<_> = baseline_first
            .iter()
            .map(|codec| {
                h264_profile_level_id_from_fmtp(codec.sdp_fmtp_line.as_deref().unwrap()).unwrap()
            })
            .collect();
        assert_eq!(baseline_first_profiles, vec!["42e01f", "640c1f"]);
    }

    /// Refs #181: two live SDP-negotiation runs (2026-07-27/28, recorded on
    /// the issue) found the publisher's offer correctly leads with H.264
    /// High-family before Constrained Baseline, but the specific
    /// profile-level-id offered -- Constrained High "640c1f" -- never
    /// matches the SFU's compiled-in H.264 codec registry, which was
    /// diagnosed to have plain/unconstrained High "64001f" registered
    /// instead. `preferred_video_codecs` now prefers an unconstrained High
    /// entry over a Constrained High one *when the local encoder reports
    /// both as separate sender capabilities* -- confirmed via a local
    /// `get_rtp_sender_capabilities`/`get_rtp_receiver_capabilities` dump
    /// (2026-08-07) that today's vendored VideoToolbox H.264 build only
    /// ever registers Constrained High, never plain High, on either side.
    /// This test exercises the reorder directly with synthetic capabilities
    /// standing in for a future/different encoder build that offers both --
    /// it does not fabricate a capability `set_codec_preferences` doesn't
    /// actually support, since libwebrtc rejects the ENTIRE codec
    /// preference list if any single entry doesn't match a real
    /// sender/receiver codec (confirmed by reading
    /// `webrtc-sys/src/rtp_transceiver.cpp`'s `set_codec_preferences`,
    /// which throws on any `RTCError` from
    /// `RtpTransceiverInterface::SetCodecPreferences`). Constrained High is
    /// still offered (just second), so a peer that only decodes it is
    /// unaffected.
    #[test]
    fn h264_high_preference_prefers_unconstrained_high_when_both_available() {
        use livekit::webrtc::rtp_parameters::RtpCodecCapability;

        fn h264(profile_level_id: &str) -> RtpCodecCapability {
            RtpCodecCapability {
                channels: None,
                clock_rate: Some(90_000),
                mime_type: "video/H264".to_string(),
                sdp_fmtp_line: Some(format!(
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile_level_id}"
                )),
            }
        }

        let constrained_high = h264("640c1f");
        let plain_high = h264("64001f");
        let baseline = h264("42e01f");

        let ordered = livekit::options::preferred_video_codecs(
            vec![constrained_high, baseline, plain_high],
            VideoCodec::H264,
            H264ProfilePreference::HighFirst,
        );
        let ordered_profiles: Vec<_> = ordered
            .iter()
            .map(|codec| {
                h264_profile_level_id_from_fmtp(codec.sdp_fmtp_line.as_deref().unwrap()).unwrap()
            })
            .collect();
        assert_eq!(ordered_profiles, vec!["64001f", "640c1f", "42e01f"]);
    }

    #[test]
    fn encoder_stats_profile_readback_uses_codec_fmtp_line() {
        let stats = vec![livekit::webrtc::stats::RtcStats::Codec(
            livekit::webrtc::stats::CodecStats {
                rtc: livekit::webrtc::stats::dictionaries::RtcStats {
                    id: "RTCCodec_96".to_string(),
                    ..Default::default()
                },
                codec: livekit::webrtc::stats::dictionaries::CodecStats {
                    mime_type: "video/H264".to_string(),
                    sdp_fmtp_line:
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f"
                            .to_string(),
                    ..Default::default()
                },
            },
        )];

        let fmtp = codec_fmtp_for_id(&stats, "RTCCodec_96").expect("codec stats must be found");
        assert_eq!(h264_profile_level_id_from_fmtp(&fmtp), Some("640c1f"));
        assert_eq!(codec_fmtp_for_id(&stats, "missing"), None);
    }

    #[test]
    fn forced_video_codec_parser_is_limited_to_spike_codecs() {
        assert_eq!(
            forced_video_codec_from_value("h264"),
            Some(VideoCodec::H264)
        );
        assert_eq!(
            forced_video_codec_from_value(" AV1 "),
            Some(VideoCodec::AV1)
        );
        assert_eq!(
            forced_video_codec_from_value("hevc"),
            Some(VideoCodec::H265)
        );
        assert_eq!(forced_video_codec_from_value("vp9"), None);
    }

    #[test]
    fn settle_reanchors_after_dwell_at_same_size() {
        let t0 = std::time::Instant::now();
        let dwell = std::time::Duration::from_millis(2000);
        let mut settle = None;
        // First mismatched frame starts the dwell.
        assert!(!PublishedTrack::settle_decides_reanchor(
            &mut settle,
            (100, 80),
            t0,
            dwell
        ));
        // Same size, dwell still pending: first_seen is PRESERVED.
        assert!(!PublishedTrack::settle_decides_reanchor(
            &mut settle,
            (100, 80),
            t0 + std::time::Duration::from_millis(1000),
            dwell
        ));
        // Same size, past the dwell: re-anchor fires and clears the state.
        assert!(PublishedTrack::settle_decides_reanchor(
            &mut settle,
            (100, 80),
            t0 + std::time::Duration::from_millis(2001),
            dwell
        ));
        assert!(settle.is_none());
    }

    #[test]
    fn settle_restarts_when_size_changes() {
        let t0 = std::time::Instant::now();
        let dwell = std::time::Duration::from_millis(2000);
        let mut settle = None;
        let _ = PublishedTrack::settle_decides_reanchor(&mut settle, (100, 80), t0, dwell);
        // Size changes at t0+1500ms: first_seen resets to the new now.
        let t1 = t0 + std::time::Duration::from_millis(1500);
        let _ = PublishedTrack::settle_decides_reanchor(&mut settle, (110, 90), t1, dwell);
        // 1s after the change (well past the original t0+dwell): still pending.
        assert!(!PublishedTrack::settle_decides_reanchor(
            &mut settle,
            (110, 90),
            t1 + std::time::Duration::from_millis(1000),
            dwell
        ));
        // Past the dwell measured from the CHANGE.
        assert!(PublishedTrack::settle_decides_reanchor(
            &mut settle,
            (110, 90),
            t1 + std::time::Duration::from_millis(2001),
            dwell
        ));
    }

    // ---- #866: camera size-mismatch recovery -------------------------------
    //
    // These drive `resolve_camera_push_size` — the whole decision unit that
    // `push_nv12` dispatches to, including its atomic re-anchor store — with a
    // synthetic clock. `PublishedTrack` itself holds an `Arc<Room>` and a
    // `NativeVideoSource` and cannot be built offline, so this is the largest
    // real unit available; keep `push_nv12` a thin dispatcher so it stays so.

    struct RecoveryHarness {
        recovery: Mutex<CameraSizeRecovery>,
        width: std::sync::atomic::AtomicU32,
        height: std::sync::atomic::AtomicU32,
        t0: std::time::Instant,
    }

    impl RecoveryHarness {
        fn new(published: (u32, u32)) -> Self {
            Self {
                recovery: Mutex::new(CameraSizeRecovery::default()),
                width: std::sync::atomic::AtomicU32::new(published.0),
                height: std::sync::atomic::AtomicU32::new(published.1),
                t0: std::time::Instant::now(),
            }
        }

        fn feed(&self, captured: (u32, u32), at_ms: u64) -> CameraPushDecision {
            resolve_camera_push_size(
                &self.recovery,
                &self.width,
                &self.height,
                captured,
                self.t0 + std::time::Duration::from_millis(at_ms),
            )
        }

        /// Feed one camera-cadence burst long enough to exhaust the drop grace,
        /// i.e. what a camera that really came back at `captured` looks like.
        /// Returns the decision for the frame that ended the grace.
        fn burst(&self, captured: (u32, u32), from_ms: u64) -> CameraPushDecision {
            let mut engaged = None;
            for frame in 0..=u64::from(CAMERA_SIZE_MISMATCH_GRACE_FRAMES) + 4 {
                let decision = self.feed(captured, from_ms + frame * 33);
                if decision.verdict == CameraPushVerdict::Push && engaged.is_none() {
                    engaged = Some(decision);
                }
            }
            engaged.expect("the burst never got past the drop grace")
        }

        fn published(&self) -> (u32, u32) {
            (
                self.width.load(Ordering::Relaxed),
                self.height.load(Ordering::Relaxed),
            )
        }
    }

    fn recovery_action_tag(
        decision: &CameraPushDecision,
    ) -> Option<crate::logging::CameraRecoveryActionTag> {
        match decision.diagnostic {
            Some(crate::logging::SentryDiagnosticEvent::CameraSizeMismatchRecovery(value)) => {
                Some(value.action)
            }
            _ => None,
        }
    }

    /// The #866 regression itself. The field log was 2190 CONSECUTIVE drops over
    /// 73s at ~30fps with no recovery, freezing the camera for every peer. Pushing
    /// must resume inside the grace, and stay resumed.
    #[test]
    fn camera_size_mismatch_recovers_and_resumes_pushing() {
        let harness = RecoveryHarness::new((1920, 1080));
        let mut drops = 0u32;
        let mut first_push_frame = None;

        // 300 frames at 33ms — the field failure's cadence, ~10s of camera.
        for frame in 0..300u64 {
            let decision = harness.feed((1280, 720), frame * 33);
            match decision.verdict {
                CameraPushVerdict::Drop => {
                    drops += 1;
                    assert!(
                        first_push_frame.is_none(),
                        "frame {frame} dropped AFTER pushing had already resumed — recovery must not \
                         fall back into dropping"
                    );
                }
                CameraPushVerdict::Push => {
                    if first_push_frame.is_none() {
                        first_push_frame = Some(frame);
                    }
                }
            }
        }

        let resumed_at = first_push_frame.expect("pushing never resumed — this is #866 recurring");
        // The grace ends at whichever limit is reached first. At 33ms/frame the
        // 30-frame limit bites just before the 1s one (frame 30 is at 990ms).
        assert_eq!(
            resumed_at,
            u64::from(CAMERA_SIZE_MISMATCH_GRACE_FRAMES),
            "recovery should resume exactly at the frame grace, not later"
        );
        assert_eq!(
            drops, CAMERA_SIZE_MISMATCH_GRACE_FRAMES,
            "exactly the grace window should drop; anything larger is a partial #866"
        );
        assert_eq!(
            harness.published(),
            (1280, 720),
            "recovery should have re-anchored the published size to the real device size"
        );
    }

    /// One diagnostic per EPISODE, not one per frame — the field log's 2190
    /// identical lines are exactly what made this invisible in triage.
    #[test]
    fn camera_size_mismatch_diagnostic_fires_once_per_episode() {
        let harness = RecoveryHarness::new((1920, 1080));
        let diagnostics = (0..300u64)
            .filter(|frame| harness.feed((1280, 720), frame * 33).diagnostic.is_some())
            .count();
        assert_eq!(
            diagnostics, 1,
            "expected exactly one diagnostic per episode"
        );

        // A run of matching frames ends the episode...
        for frame in 300..320u64 {
            assert!(harness.feed((1280, 720), frame * 33).diagnostic.is_none());
        }
        // ...and a fresh mismatch afterwards is a NEW episode that reports again.
        let second: usize = (400..700u64)
            .filter(|frame| harness.feed((640, 480), frame * 33).diagnostic.is_some())
            .count();
        assert_eq!(second, 1, "a new episode must report exactly once as well");
    }

    /// Bounded recovery (#841's lesson): re-anchoring is rate-limited, and a frame
    /// inside the cooldown letterboxes instead — it is never dropped.
    #[test]
    fn camera_reanchor_is_rate_limited() {
        let harness = RecoveryHarness::new((1920, 1080));
        // First recovery re-anchors at ~990ms.
        let first = harness.burst((1280, 720), 0);
        assert_eq!(
            recovery_action_tag(&first),
            Some(crate::logging::CameraRecoveryActionTag::Reanchor)
        );
        assert_eq!(harness.published(), (1280, 720));

        // A second size change whose recovery lands inside CAMERA_REANCHOR_COOLDOWN
        // letterboxes instead — pushed, never dropped, published size unchanged.
        let inside = harness.burst((640, 480), 1_200);
        assert_eq!(inside.verdict, CameraPushVerdict::Push);
        assert_eq!(
            recovery_action_tag(&inside),
            Some(crate::logging::CameraRecoveryActionTag::Letterbox)
        );
        assert_eq!(
            harness.published(),
            (1280, 720),
            "a recovery inside the cooldown must letterbox, not re-anchor again"
        );

        // Past the cooldown the same episode may re-anchor.
        let after_cooldown = harness.feed(
            (640, 480),
            CAMERA_REANCHOR_COOLDOWN.as_millis() as u64 + 1_000,
        );
        assert_eq!(after_cooldown.verdict, CameraPushVerdict::Push);
        assert_eq!(harness.published(), (640, 480));
    }

    /// A flapping source must not drive an endless re-anchor/encoder-recreation
    /// loop: past the flap budget the recovery settles on letterboxing for good.
    #[test]
    fn camera_size_flapping_settles_on_letterbox() {
        let harness = RecoveryHarness::new((1920, 1080));
        // Flap slower than the cooldown, so the rate limit never masks what the
        // flap guard itself is supposed to catch.
        let step = CAMERA_REANCHOR_COOLDOWN.as_millis() as u64 + 1_100;
        for (index, size) in [(1280, 720), (640, 480), (1280, 720)].iter().enumerate() {
            harness.burst(*size, step * index as u64);
        }
        let locked = harness.published();

        // The budget is spent. Every further frame letterboxes: pushed, never
        // dropped, and the published size stops moving for good.
        let mut at = step * 3;
        for size in [(640, 480), (1280, 720), (320, 240)]
            .iter()
            .cycle()
            .take(60)
        {
            at += 250;
            let decision = harness.feed(*size, at);
            assert_eq!(
                decision.verdict,
                CameraPushVerdict::Push,
                "a flapping source must still keep frames flowing"
            );
            assert_eq!(
                harness.published(),
                locked,
                "the flap guard must stop re-anchoring once the budget is spent"
            );
        }

        // A new episode after the lock reports letterbox, never reanchor.
        for frame in 0..20u64 {
            harness.feed(locked, at + frame * 33);
        }
        let reported = (0..60u64)
            .filter_map(|frame| {
                recovery_action_tag(&harness.feed((320, 240), at + 1_000 + frame * 33))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reported,
            vec![crate::logging::CameraRecoveryActionTag::Letterbox]
        );
    }

    /// A one-off glitch must still drop (that behaviour is correct and cheap);
    /// what must never happen is the drop becoming permanent.
    #[test]
    fn camera_size_match_resets_the_drop_grace() {
        let harness = RecoveryHarness::new((1920, 1080));
        assert_eq!(
            harness.feed((1280, 720), 0).verdict,
            CameraPushVerdict::Drop
        );
        for frame in 1..10u64 {
            assert_eq!(
                harness.feed((1920, 1080), frame * 33).verdict,
                CameraPushVerdict::Push
            );
        }
        // A much later isolated mismatch gets a FRESH grace window, so it drops
        // again rather than inheriting the earlier run's spent budget.
        assert_eq!(
            harness.feed((1280, 720), 60_000).verdict,
            CameraPushVerdict::Drop
        );
        assert_eq!(
            harness.published(),
            (1920, 1080),
            "an isolated glitch must not re-anchor anything"
        );
    }

    #[test]
    fn camera_geometry_bucket_classifies_common_camera_sizes() {
        use crate::logging::GeometryBucket;
        assert_eq!(camera_geometry_bucket(0, 720), GeometryBucket::Unknown);
        assert_eq!(camera_geometry_bucket(160, 120), GeometryBucket::Tiny);
        assert_eq!(camera_geometry_bucket(640, 480), GeometryBucket::Small);
        assert_eq!(camera_geometry_bucket(1280, 720), GeometryBucket::Medium);
        assert_eq!(camera_geometry_bucket(1920, 1080), GeometryBucket::Large);
        assert_eq!(
            camera_geometry_bucket(3840, 2160),
            GeometryBucket::VeryLarge
        );
    }

    // ---- #866 residue: PublishDropStreak end-to-end ------------------------
    //
    // Drives `push_drop_streak_diagnostic` -- the exact seam
    // `PublishedTrack::record_push_outcome` calls -- through a #866-shaped
    // storm (a long run of consecutive failed camera pushes, ~30fps cadence
    // matching the field storm) and asserts the `DropStreakDetector` ->
    // `PublishDropStreak` diagnostic path actually fires. `PublishedTrack`
    // itself cannot be built offline (see the `RecoveryHarness` doc comment
    // above), so this is the largest real unit available -- pinning that the
    // NEXT field storm of this shape is visible in Sentry, which nothing
    // before this test proved end-to-end.

    #[test]
    fn publish_drop_streak_storm_trips_the_diagnostic_for_a_camera_track() {
        let detector = Mutex::new(crate::logging::DropStreakDetector::default());
        let t0 = std::time::Instant::now();
        let mut fired = None;
        let mut fired_at = None;
        for frame in 0..100u64 {
            let now = t0 + std::time::Duration::from_millis(frame * 33);
            if let Some(event) =
                push_drop_streak_diagnostic(&detector, "petal-camera-alice", PushStreakOutcome::Failed, now)
            {
                fired = Some(event);
                fired_at = Some(frame);
                break;
            }
        }
        // Pins that it does NOT fire before the streak/duration threshold is
        // actually crossed -- a mutated `if tripped { return None }` (the
        // inverted guard) still passed this test's predecessor by firing on
        // frame 0, since "not tripped" is the common case. Both the
        // consecutive-frame floor (30) and the 33ms cadence's ~1s duration
        // floor put the real crossing well past a handful of frames.
        assert!(
            fired_at.is_some_and(|frame| frame >= 25),
            "fired too early ({fired_at:?}) -- must not trip before the real streak/duration threshold"
        );
        let event =
            fired.expect("a sustained camera push-drop storm must trip PublishDropStreak (#866)");
        match event {
            crate::logging::SentryDiagnosticEvent::PublishDropStreak(diagnostic) => {
                assert_eq!(diagnostic.scope, crate::logging::StormScopeTag::Camera);
                assert_eq!(diagnostic.role, crate::logging::DiagnosticRole::Sharer);
            }
            other => panic!("expected PublishDropStreak, got {other:?}"),
        }
    }

    #[test]
    fn publish_drop_streak_storm_scopes_a_window_share_track_separately() {
        let detector = Mutex::new(crate::logging::DropStreakDetector::default());
        let t0 = std::time::Instant::now();
        let mut fired = None;
        let mut fired_at = None;
        for frame in 0..100u64 {
            let now = t0 + std::time::Duration::from_millis(frame * 33);
            if let Some(event) =
                push_drop_streak_diagnostic(&detector, "petal-window-1234", PushStreakOutcome::Failed, now)
            {
                fired = Some(event);
                fired_at = Some(frame);
                break;
            }
        }
        assert!(
            fired_at.is_some_and(|frame| frame >= 25),
            "fired too early ({fired_at:?}) -- must not trip before the real streak/duration threshold"
        );
        match fired.expect("a sustained window-share drop storm must also trip the diagnostic") {
            crate::logging::SentryDiagnosticEvent::PublishDropStreak(diagnostic) => {
                assert_eq!(diagnostic.scope, crate::logging::StormScopeTag::WindowShare);
            }
            other => panic!("expected PublishDropStreak, got {other:?}"),
        }
    }

    /// A brief hiccup (occasional successful pushes interleaved) must never
    /// trip the streak -- only a SUSTAINED run of failures should. This is
    /// what distinguishes #866's real storm from ordinary backpressure.
    #[test]
    fn publish_drop_streak_does_not_trip_on_an_intermittent_hiccup() {
        let detector = Mutex::new(crate::logging::DropStreakDetector::default());
        let t0 = std::time::Instant::now();
        for frame in 0..200u64 {
            let now = t0 + std::time::Duration::from_millis(frame * 33);
            // Every 5th push succeeds, resetting the streak before it can
            // reach the consecutive-frame threshold.
            let outcome = if frame % 5 == 0 {
                PushStreakOutcome::Published
            } else {
                PushStreakOutcome::Failed
            };
            let fired =
                push_drop_streak_diagnostic(&detector, "petal-camera-alice", outcome, now);
            assert!(
                fired.is_none(),
                "an intermittent hiccup with regular successful pushes must never trip the storm detector"
            );
        }
    }

    /// PETAL-DESKTOP-4Y: a window held below the publish floor skips every
    /// frame on purpose. That is not a dropped push, so publish-drop-streak
    /// must stay quiet however long it lasts.
    #[test]
    fn a_window_held_below_the_publish_floor_never_trips_publish_drop_streak() {
        let detector = Mutex::new(crate::logging::DropStreakDetector::default());
        let t0 = std::time::Instant::now();
        for frame in 0..600u64 {
            let now = t0 + std::time::Duration::from_millis(frame * 33);
            let outcome = push_streak_outcome(Err(PushMiss::SkippedDegenerate));
            assert_eq!(outcome, PushStreakOutcome::SkippedDegenerate);
            assert!(
                push_drop_streak_diagnostic(&detector, "petal-window-1234", outcome, now).is_none(),
                "a degenerate skip tripped publish-drop-streak at frame {frame}"
            );
        }
        // A skip is neutral, not a success: real failures around skips still trip.
        let mut fired = false;
        for frame in 600..800u64 {
            let now = t0 + std::time::Duration::from_millis(frame * 33);
            let miss = if frame % 2 == 0 {
                PushMiss::SkippedDegenerate
            } else {
                PushMiss::Failed
            };
            let outcome = push_streak_outcome(Err(miss));
            fired |= push_drop_streak_diagnostic(&detector, "petal-window-1234", outcome, now)
                .is_some();
        }
        assert!(fired, "skips interleaved with real failures must not mask the streak");
        assert_eq!(push_streak_outcome(Err(PushMiss::Failed)), PushStreakOutcome::Failed);
    }

    /// The skip reaches the streak as `SkippedDegenerate` through the push's
    /// own result, never shared track state, and the public entry points
    /// still report it as `None`. `PublishedTrack` cannot be built offline.
    #[test]
    fn a_degenerate_skip_travels_in_the_push_result_to_record_push_outcome() {
        let src = include_str!("publisher.rs");
        let start = src.find(concat!("    fn record_push_", "outcome(")).expect("record_push_outcome");
        let end = start + src[start..].find("\n    }\n").expect("end");
        let record = &src[start..end];
        assert!(record.contains(concat!("outcome: Push", "Result")), "{record}");
        assert!(record.contains(concat!("push_streak_outcome(", "outcome)")), "{record}");
        assert_eq!(src.matches(concat!("self.record_push_outcome(", "result);")).count(), 2);
        assert_eq!(src.matches(concat!("        result.", "ok()\n    }")).count(), 2);
        assert_eq!(
            push_streak_outcome(Ok(PublishedFrameTiming {
                convert_ms: 0.0,
                capture_frame_return_ms: 0.0,
                capture_age_ms: 0.0,
                frame_id: 1,
                source_accepted: false,
            })),
            PushStreakOutcome::Published
        );
    }

    /// #520 already keeps the wedge guard away from a skipping share: a skip
    /// never reaches the source, so the guard sees zero input and stays idle.
    #[test]
    fn a_degenerate_skip_gives_the_wedge_guard_no_input() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        for _ in 0..30 {
            note_frame_pushed(&counter, None);
        }
        let mut prev = 0;
        let sample = encoder_output_sample_for_poll(
            counter.load(std::sync::atomic::Ordering::Relaxed),
            &mut prev,
            0,
            RUNG_FUNDED_MIN_BITRATE_BPS * 4.0,
            0.0,
        );
        assert_eq!(sample.frames_pushed, 0);
        assert!(!sample.looks_wedged(), "a skipping share must never look wedged");
    }

    // #714: `letterbox_scale_i420` was previously exercised only through
    // `push_bgra` (Windows, fcbfa4f4) with no direct test of its own. It is
    // now ALSO the mechanism `push_i420_letterboxed` uses for the NV12 path
    // (macOS window shares + camera fallback), so a correctness bug here
    // would now affect both platforms. Solid-fill the source with a known
    // non-border color and assert the padding stays exactly black
    // (Y=16, U=V=128 -- the values `letterbox_scale_i420`'s own doc comment
    // specifies) while the scaled content lands centered, not just "some
    // non-black pixels exist somewhere."
    #[test]
    fn letterbox_scale_i420_pads_with_black_and_centers_content() {
        // Source is wider-than-tall relative to the destination, so the
        // scaled content is letterboxed with black bars top and bottom.
        let src_w = 100u32;
        let src_h = 50u32;
        let dst_w = 100u32;
        let dst_h = 100u32;

        let mut src = I420Buffer::new(src_w, src_h);
        {
            let (y, u, v) = src.data_mut();
            y.fill(200); // distinct from the Y=16 black-fill constant
            u.fill(90);
            v.fill(180);
        }
        let mut dst = I420Buffer::new(dst_w, dst_h);
        PublishedTrack::letterbox_scale_i420(&src, src_w, src_h, &mut dst, dst_w, dst_h);

        let (dst_sy, dst_su, dst_sv) = dst.strides();
        let (dst_y, dst_u, dst_v) = dst.data();

        // fit = min(100/100, 100/50) = 1.0 -> scaled content is 100x50,
        // centered vertically: rows [0,25) and [75,100) are pure black bars.
        let top_bar_row = 5usize;
        assert_eq!(
            dst_y[top_bar_row * dst_sy as usize],
            16,
            "top bar must be black (Y=16)"
        );
        let bottom_bar_row = 95usize;
        assert_eq!(
            dst_y[bottom_bar_row * dst_sy as usize],
            16,
            "bottom bar must be black (Y=16)"
        );
        let bottom_bar_chroma_row = bottom_bar_row / 2;
        assert_eq!(
            dst_u[bottom_bar_chroma_row * dst_su as usize],
            128,
            "bottom bar chroma must be neutral (U=128)"
        );
        assert_eq!(
            dst_v[bottom_bar_chroma_row * dst_sv as usize],
            128,
            "bottom bar chroma must be neutral (V=128)"
        );

        // The center row (inside the scaled 100x50 region, y=50) must carry
        // the source's fill value through unchanged, not the black padding.
        let center_row = 50usize;
        assert_eq!(
            dst_y[center_row * dst_sy as usize],
            200,
            "scaled content must be centered and preserve source luma"
        );
    }

    /// A screen share published with the vendor seams this PR adds, at the
    /// geometry the Windows share uses.
    fn screen_share_publish_options(
        min_bitrate: Option<u64>,
    ) -> livekit::options::TrackPublishOptions {
        livekit::options::TrackPublishOptions {
            source: livekit::prelude::TrackSource::Screenshare,
            min_bitrate,
            ..Default::default()
        }
    }

    #[test]
    fn a_publish_min_bitrate_lands_on_the_top_encoding_only() {
        let encodings = livekit::options::compute_video_encodings(
            1920,
            1080,
            &screen_share_publish_options(Some(12_000_000)),
        );
        // Without a ladder "top encoding only" would be vacuous.
        assert!(
            encodings.len() > 1,
            "expected a multi-rung ladder, got {encodings:?}"
        );

        let top_max = encodings
            .iter()
            .map(|encoding| encoding.max_bitrate.unwrap_or(0))
            .max()
            .expect("a ladder has a top rung");
        for encoding in &encodings {
            let expected = (encoding.max_bitrate.unwrap_or(0) == top_max).then_some(12_000_000);
            assert_eq!(
                encoding.min_bitrate, expected,
                "only the top encoding carries the floor"
            );
        }
    }

    #[test]
    fn an_absent_publish_min_bitrate_leaves_the_computed_ladder_alone() {
        let with_floor = livekit::options::compute_video_encodings(
            1920,
            1080,
            &screen_share_publish_options(Some(12_000_000)),
        );
        let without = livekit::options::compute_video_encodings(
            1920,
            1080,
            &screen_share_publish_options(None),
        );

        assert_eq!(with_floor.len(), without.len());
        assert!(without
            .iter()
            .all(|encoding| encoding.min_bitrate.is_none()));
        // The floor must not change any rung's ceiling either: it is an
        // allocator bound, not a second bitrate guess.
        let ceilings = |encodings: &[livekit::webrtc::rtp_parameters::RtpEncodingParameters]| {
            encodings
                .iter()
                .map(|encoding| encoding.max_bitrate)
                .collect::<Vec<_>>()
        };
        assert_eq!(ceilings(&with_floor), ceilings(&without));
    }

    #[test]
    fn a_min_bitrate_survives_the_bridge_into_webrtc() {
        use webrtc_sys::rtp_parameters as sys_rp;

        let unset: sys_rp::ffi::RtpEncodingParameters =
            livekit::webrtc::rtp_parameters::RtpEncodingParameters::default().into();
        assert!(!unset.has_min_bitrate_bps);
        assert_eq!(unset.min_bitrate_bps, 0);

        let set = livekit::webrtc::rtp_parameters::RtpEncodingParameters {
            min_bitrate: Some(12_000_000),
            ..Default::default()
        };
        let native_min: sys_rp::ffi::RtpEncodingParameters = set.into();
        assert!(native_min.has_min_bitrate_bps);
        assert_eq!(native_min.min_bitrate_bps, 12_000_000);
    }

    #[test]
    fn camera_share_live_bounds_caps_higher_res_never_raises_lower_res_and_clamps_floor() {
        let base_480p15 = camera_video_encoding(640, 480, 15.0).max_bitrate;
        let base_720p30 = camera_video_encoding(1280, 720, 30.0).max_bitrate;
        let base_1080p30 = camera_video_encoding(1920, 1080, 30.0).max_bitrate;
        let base_4k30 = camera_video_encoding(3840, 2160, 30.0).max_bitrate;
        assert_eq!(base_480p15, CAMERA_MIN_BITRATE_BPS);
        assert_eq!(base_720p30, CAMERA_MAX_BITRATE_BPS);
        assert!(base_1080p30 > CAMERA_SHARE_LIVE_MAX_BITRATE_BPS);
        assert_eq!(base_4k30, CAMERA_MAX_CEILING_BPS);

        // No active shares: full base ceiling, no share-live floor.
        for base in [base_480p15, base_720p30, base_1080p30, base_4k30] {
            assert_eq!(
                camera_share_live_bounds(base, 0, true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)),
                CameraBitrateBounds {
                    max_bitrate: base,
                    min_bitrate: None,
                }
            );
        }

        // Active share with floor enabled (Windows): 720p/1080p/4K cap to 2.5 Mbps
        // with a 500 kbps floor; 480p15 keeps its 500 kbps ceiling (never raised)
        // and clamps its floor to max_bitrate / 2 (250 kbps).
        assert_eq!(
            camera_share_live_bounds(base_720p30, 1, true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)),
            CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS),
            }
        );
        assert_eq!(
            camera_share_live_bounds(
                base_1080p30,
                1,
                true,
                Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)
            ),
            CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS),
            }
        );
        assert_eq!(
            camera_share_live_bounds(base_4k30, 2, true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)),
            CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS),
            }
        );
        assert_eq!(
            camera_share_live_bounds(base_480p15, 1, true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)),
            CameraBitrateBounds {
                max_bitrate: base_480p15,
                min_bitrate: Some(base_480p15 / MIN_BITRATE_CEILING_DIVISOR),
            }
        );

        // An override above max_bitrate / 2 still clamps to max_bitrate / 2.
        assert_eq!(
            camera_share_live_bounds(base_1080p30, 1, true, Some(2_000_000)),
            CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: Some(CAMERA_SHARE_LIVE_MAX_BITRATE_BPS / MIN_BITRATE_CEILING_DIVISOR),
            }
        );

        // PETAL_CAMERA_MIN_BITRATE=0 disables the share-live floor outright.
        assert_eq!(camera_share_live_requested_floor_bps_from_raw(Some("0")), None);
        assert_eq!(
            camera_share_live_requested_floor_bps_from_raw(None),
            Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)
        );
        assert_eq!(
            camera_share_live_requested_floor_bps_from_raw(Some("750000")),
            Some(750_000)
        );
        assert_eq!(
            camera_share_live_requested_floor_bps_from_raw(Some("not-a-number")),
            Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)
        );
        assert_eq!(
            camera_share_live_bounds(base_1080p30, 1, true, Some(0)),
            CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: None,
            }
        );
        assert_eq!(
            camera_share_live_bounds(base_1080p30, 1, true, None),
            CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: None,
            }
        );

        // allow_floor=false (macOS #224 invariant): keeps min_bitrate = None while
        // still capping >720p ceilings and never raising 480p.
        assert_eq!(
            camera_share_live_bounds(
                base_1080p30,
                1,
                false,
                Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)
            ),
            CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: None,
            }
        );
        assert_eq!(
            camera_share_live_bounds(
                base_480p15,
                1,
                false,
                Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS)
            ),
            CameraBitrateBounds {
                max_bitrate: base_480p15,
                min_bitrate: None,
            }
        );
    }

    #[test]
    fn camera_share_policy_state_transitions_only_on_zero_one_boundaries() {
        let base_1080p = camera_video_encoding(1920, 1080, 30.0).max_bitrate;
        let mut policy =
            CameraSharePolicyState::new(true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS));

        // Camera starts with no active shares: no immediate transition.
        assert_eq!(
            policy.on_camera_registered(1, base_1080p),
            CameraSharePolicyTransition::None
        );

        // 0 -> 1 engages the cap and floor.
        assert_eq!(
            policy.on_window_share_started(),
            CameraSharePolicyTransition::Engaged(CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS),
            })
        );
        // 1 -> 2 is a no-op (no churn).
        assert_eq!(
            policy.on_window_share_started(),
            CameraSharePolicyTransition::None
        );
        assert_eq!(policy.active_window_shares(), 2);

        // 2 -> 1 stays engaged with no transition.
        assert_eq!(
            policy.on_window_share_stopped(),
            CameraSharePolicyTransition::None
        );
        assert_eq!(policy.active_window_shares(), 1);

        // 1 -> 0 releases back to the base ceiling and clears the floor.
        assert_eq!(
            policy.on_window_share_stopped(),
            CameraSharePolicyTransition::Released(CameraBitrateBounds {
                max_bitrate: base_1080p,
                min_bitrate: None,
            })
        );
        assert_eq!(policy.active_window_shares(), 0);

        // Extra stop at 0 is a no-op and never underflows.
        assert_eq!(
            policy.on_window_share_stopped(),
            CameraSharePolicyTransition::None
        );
        assert_eq!(policy.active_window_shares(), 0);
    }

    #[test]
    fn camera_share_policy_state_engages_when_camera_starts_during_live_share() {
        let base_4k = camera_video_encoding(3840, 2160, 30.0).max_bitrate;
        let mut policy =
            CameraSharePolicyState::new(true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS));

        // Share starts before camera: no camera to update yet.
        assert_eq!(
            policy.on_window_share_started(),
            CameraSharePolicyTransition::None
        );
        assert_eq!(policy.active_window_shares(), 1);

        // Camera registers while share is live: immediately engaged.
        assert_eq!(
            policy.on_camera_registered(1, base_4k),
            CameraSharePolicyTransition::Engaged(CameraBitrateBounds {
                max_bitrate: CAMERA_SHARE_LIVE_MAX_BITRATE_BPS,
                min_bitrate: Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS),
            })
        );

        // Share later stops: releases back to base 4K ceiling + None floor.
        assert_eq!(
            policy.on_window_share_stopped(),
            CameraSharePolicyTransition::Released(CameraBitrateBounds {
                max_bitrate: base_4k,
                min_bitrate: None,
            })
        );
    }

    #[test]
    fn camera_share_policy_state_gates_startup_floor_release_and_stale_unregistration() {
        let mut policy =
            CameraSharePolicyState::new(true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS));

        policy.on_camera_registered(1, CAMERA_MAX_BITRATE_BPS);
        assert!(policy.can_release_startup_floor(1));
        assert!(!policy.can_release_startup_floor(2));

        // Startup-floor release is suppressed while any share is active.
        policy.on_window_share_started();
        assert!(!policy.can_release_startup_floor(1));
        policy.on_window_share_started();
        policy.on_window_share_stopped();
        assert!(!policy.can_release_startup_floor(1));

        // Allowed again once all shares have stopped.
        policy.on_window_share_stopped();
        assert!(policy.can_release_startup_floor(1));

        // Replacing camera 1 with camera 2 supersedes camera 1; unregistering
        // stale camera 1 is ignored and does not disturb camera 2.
        policy.on_camera_registered(2, CAMERA_MAX_BITRATE_BPS);
        assert!(!policy.can_release_startup_floor(1));
        assert!(policy.can_release_startup_floor(2));
        assert!(!policy.on_camera_unregistered(1));
        assert!(policy.can_release_startup_floor(2));

        // Unregistering camera 2 clears it.
        assert!(policy.on_camera_unregistered(2));
        assert!(!policy.can_release_startup_floor(2));
    }

    #[test]
    fn window_share_coexistence_release_guard_is_idempotent() {
        let coexistence = Arc::new(CameraShareCoexistence::new());
        coexistence.on_window_share_started();
        coexistence.on_window_share_started();
        assert_eq!(
            coexistence
                .state
                .lock_unpoisoned()
                .policy
                .active_window_shares(),
            2
        );

        // Simulate PublishedTrack::unpublish followed by Drop on the same share.
        let share_one_released = AtomicBool::new(false);
        let release_share_one = || {
            if !share_one_released.swap(true, Ordering::AcqRel) {
                coexistence.on_window_share_stopped();
            }
        };
        release_share_one();
        release_share_one();
        assert_eq!(
            coexistence
                .state
                .lock_unpoisoned()
                .policy
                .active_window_shares(),
            1
        );

        let share_two_released = AtomicBool::new(false);
        if !share_two_released.swap(true, Ordering::AcqRel) {
            coexistence.on_window_share_stopped();
        }
        assert_eq!(
            coexistence
                .state
                .lock_unpoisoned()
                .policy
                .active_window_shares(),
            0
        );
    }
    #[test]
    fn camera_republish_keeps_the_startup_floor_when_no_share_was_ever_live() {
        let base = camera_video_encoding(1280, 720, 30.0).max_bitrate;
        let no_share =
            camera_share_live_bounds(base, 0, true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS));
        // Published with the Windows startup floor and no share live: the SDK
        // republish restores that floor, so it is left in place and its
        // release restarts instead of being cleared on the spot (#225 / #275).
        assert_eq!(
            camera_republish_action(0, false, Some(CAMERA_MIN_BITRATE_BPS), no_share),
            CameraRepublishAction::RestartStartupFloorRelease(CAMERA_MIN_BITRATE_BPS)
        );
        // No startup floor (macOS, or PETAL_CAMERA_MIN_BITRATE=0): nothing to do.
        assert_eq!(
            camera_republish_action(0, false, None, no_share),
            CameraRepublishAction::Leave
        );
    }

    #[test]
    fn camera_republish_reapplies_bounds_the_sdk_options_cannot_restore() {
        let base = camera_video_encoding(1920, 1080, 30.0).max_bitrate;
        let share_live =
            camera_share_live_bounds(base, 1, true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS));
        let no_share =
            camera_share_live_bounds(base, 0, true, Some(CAMERA_SHARE_LIVE_MIN_BITRATE_BPS));
        // A share is live: share-live bounds win whatever the options carried.
        assert_eq!(
            camera_republish_action(1, false, Some(CAMERA_MIN_BITRATE_BPS), share_live),
            CameraRepublishAction::Apply(share_live)
        );
        assert_eq!(
            camera_republish_action(2, true, None, share_live),
            CameraRepublishAction::Apply(share_live)
        );
        // Published under share-live bounds, share since stopped: the stale
        // capped options are replaced with the base ceiling and no floor.
        assert_eq!(
            camera_republish_action(0, true, None, no_share),
            CameraRepublishAction::Apply(CameraBitrateBounds {
                max_bitrate: base,
                min_bitrate: None,
            })
        );
    }

    #[test]
    fn offload_camera_bounds_ffi_never_runs_on_the_calling_thread() {
        fn assert_offloaded() {
            let caller = std::thread::current().id();
            let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            offload_camera_bounds_ffi(move || {
                // Blocks until the caller has returned from the offload call;
                // run inline, this would stall the caller for the full timeout.
                let gated = gate_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok();
                done_tx.send((std::thread::current().id(), gated)).unwrap();
            });
            gate_tx.send(()).unwrap();
            let (ran_on, gated) = done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_ne!(ran_on, caller);
            assert!(
                gated,
                "offloaded work must not run before the caller returns"
            );
        }

        // `PublishedTrack::drop` outside any runtime.
        assert_offloaded();
        // The room event fanout task on a tokio runtime.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async { assert_offloaded() });
    }

    #[test]
    fn window_share_stop_does_not_block_on_a_held_apply_lock() {
        let coexistence = Arc::new(CameraShareCoexistence::new());
        let track = LocalVideoTrack::create_video_track(
            "petal-camera-test",
            RtcVideoSource::Native(camera_video_source(1280, 720)),
        );
        coexistence.register_camera(track, CAMERA_MAX_BITRATE_BPS, false, None);
        coexistence.on_window_share_started();

        // A slow FFI apply elsewhere holds `apply_lock`. The 1 -> 0 release
        // (the `PublishedTrack::drop` path) must still return at once.
        let held = coexistence.apply_lock.lock_unpoisoned();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let stopper = Arc::clone(&coexistence);
        std::thread::spawn(move || {
            stopper.on_window_share_stopped();
            done_tx.send(()).unwrap();
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok(),
            "on_window_share_stopped blocked on apply_lock"
        );
        assert_eq!(
            coexistence
                .state
                .lock_unpoisoned()
                .policy
                .active_window_shares(),
            0
        );
        drop(held);
    }
}
