#ifndef WEBRTC_MF_H264_ENCODER_IMPL_H_
#define WEBRTC_MF_H264_ENCODER_IMPL_H_

// Windows Media Foundation H.264 hardware encoder for libwebrtc, modeled on
// Chromium's MediaFoundationVideoEncodeAccelerator (media/gpu/windows/):
// a dedicated encoder thread drives the MFT through the generic asynchronous
// contract — IMFMediaEventGenerator events (METransformNeedInput /
// METransformHaveOutput) feed a pending input queue and pull output samples.
// No per-frame drain, no vendor-specific workarounds.
//
// Compiled only on Windows (USE_MF_VIDEO_CODEC in build.rs).

#include <codecapi.h>
#include <mfobjects.h>
#include <mftransform.h>
#include <strmif.h>
#include <wrl/client.h>
#include <wrl/implements.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <deque>
#include <memory>
#include <mutex>
#include <thread>
#include <vector>

#include "api/video/i420_buffer.h"
#include "api/video/video_codec_constants.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_encoder.h"
#include "common_video/h264/h264_bitstream_parser.h"
#include "h264_sps.h"

namespace webrtc {

class MfH264EncoderImpl : public VideoEncoder {
 public:
  explicit MfH264EncoderImpl(const SdpVideoFormat& format);
  ~MfH264EncoderImpl() override;

  static bool IsSupported();

  int32_t InitEncode(const VideoCodec* codec_settings,
                     const Settings& settings) override;

  int32_t RegisterEncodeCompleteCallback(
      EncodedImageCallback* callback) override;

  int32_t Release() override;

  int32_t Encode(const VideoFrame& frame,
                 const std::vector<VideoFrameType>* frame_types) override;

  void SetRates(const RateControlParameters& rc_parameters) override;

  EncoderInfo GetEncoderInfo() const override;

 private:
  // One queued input frame, waiting for a METransformNeedInput event.
  struct PendingInput {
    Microsoft::WRL::ComPtr<IMFSample> sample;
    uint32_t rtp_timestamp = 0;  // 90 kHz units, echoed onto the output
    bool keyframe = false;
  };

  // Metadata echoed to ProcessOutput to tag the encoded image.
  struct OutputMetadata {
    uint32_t rtp_timestamp = 0;
    bool keyframe = false;
  };

 public:
  // Shared with the IMFAsyncCallback proxy so an OS-thread event callback
  // never touches `this` (avoids use-after-free on shutdown). The encoder
  // thread owns the MFT and all dispatch. Public because the proxy (defined
  // in the anonymous namespace of the .cpp) must construct it.
  struct AsyncState {
    std::mutex mutex;
    std::condition_variable cv;
    std::deque<std::pair<MediaEventType, HRESULT>> events;
    bool stopped = false;
  };

 private:

  int32_t ConfigureMft(int width, int height, int max_framerate,
                       uint32_t target_bps);
  // Shared MFT bring-up: find+activate a hardware encoder, unlock the async
  // contract, negotiate types, start the event loop + encoder thread. Used by
  // both InitEncode and ReconfigureMft.
  int32_t InitMft(int width, int height);
  void HandleEvent(MediaEventType event_type, HRESULT status);
  // Rebuild the MFT + event loop at a new resolution, IN PLACE (Chromium's
  // MFVEA re-init on resolution change; no track republish, no encoder churn).
  // Called from Encode when the source frame size changes; the receiver
  // renegotiates via the new SPS (format-change path).
  int32_t ReconfigureMft(int new_width, int new_height);
  void EncoderThreadMain();
  void FeedInputs();
  void ProcessOutput();
  void ApplyLowLatencySettings();
  // Complete async-MFT teardown (Chromium MFVEA Reset() sequence).
  void TeardownMft();

  // The one rate-control decision for this encoder. Resolved from the codec
  // mode (plus documented env overrides), then applied in exactly one place, so
  // that one source's policy can never fall through into the other's.
  enum class RateControlPolicy {
    // Set nothing and leave the driver's own mode alone. No longer any source's
    // default; reachable only through the camera's documented
    // `PETAL_MF_CAMERA_RATE_CONTROL=default` arm.
    DriverDefault,
    // Constant bitrate at the target. Default for BOTH sources.
    //
    // Screensharing moved here from DriverDefault: with the driver's own mode
    // the hardware encoder clamped QP at its ceiling while the congestion
    // controller ramped, which was the startup screen-text quality ramp. The
    // fix that actually removed it was raising the allocation (see
    // `TrackPublishOptions::min_bitrate`); CBR is kept as the explicit mode
    // because a driver default is whatever each GPU vendor chooses, which is
    // not something a cross-vendor validation can reason about.
    Cbr,
    // Bounded VBR: mean at the target, peak at 2x. Camera experiment arm.
    PeakVbr,
  };
  RateControlPolicy ResolveRateControlPolicy(const char** source) const;
  void ApplyRateControlPolicy(RateControlPolicy policy, const char* source);

  /// One-shot (per distinct SPS) report of the profile/level the MFT ACTUALLY
  /// emitted, read out of the encoded bitstream. See `ProcessOutput`.
  void MaybeLogEmittedSps();
  Microsoft::WRL::ComPtr<IMFTransform> mft_;
  Microsoft::WRL::ComPtr<IMFMediaEventGenerator> event_generator_;
  Microsoft::WRL::ComPtr<ICodecAPI> codec_api_;
  Microsoft::WRL::ComPtr<IMFAsyncCallback> async_callback_;
  DWORD input_stream_id_ = 0;
  DWORD output_stream_id_ = 0;

  // Encoder thread + queues (Chromium's pending_input_queue_ equivalent).
  std::thread encoder_thread_;
  std::shared_ptr<AsyncState> async_state_;
  std::mutex input_mutex_;
  std::deque<PendingInput> pending_input_queue_;
  std::deque<OutputMetadata> output_metadata_queue_;
  // Atomic count of queued inputs so the encoder thread can be woken to feed
  // the MFT immediately when it is known to be waiting (Chromium's
  // 'if (encoder_needs_input_counter_ > 0) FeedInputs()' kick), without
  // racing on the deque itself.
  std::atomic<int> pending_input_count_{0};

  // True when the MFT provides its own output samples (Chromium reads
  // GetOutputStreamInfo flags; caller-allocated samples are used otherwise).
  bool mft_provides_output_samples_ = false;
  Microsoft::WRL::ComPtr<IMFSample> output_sample_storage_;
  Microsoft::WRL::ComPtr<IMFMediaBuffer> output_buffer_storage_;

  const SdpVideoFormat format_;
  EncodedImageCallback* encoded_image_callback_ = nullptr;

  std::atomic<bool> configured_{false};
  std::atomic<bool> encode_failed_{false};
  int need_input_counter_ = 0;

  int width_ = 0;
  int height_ = 0;
  int max_framerate_ = 0;
  uint32_t target_bps_ = 0;
  // VideoCodecMode this encoder was configured for. Screen content and camera
  // content want opposite rate control, so the codec mode is a real input to
  // the policy rather than a caller-side detail. Atomic because WebRTC may call
  // the const GetEncoderInfo() from a different queue than InitEncode().
  std::atomic<VideoCodecMode> codec_mode_{VideoCodecMode::kRealtimeVideo};
  // Set by InitEncode() once the codec mode is known to be realtime video.
  // GetEncoderInfo() reports ScalingSettings::kOff until then, so a screen
  // share encoder queried before InitEncode() never advertises QP scaling.
  std::atomic<bool> quality_scaling_enabled_{false};
  // Screen-share MFTs are kept deliberately shallow: stale frames are less
  // useful than the newest frame for an interactive share.
  bool low_latency_ = false;
  // Bounded `set_rates` diagnostic cadence: the first call proves the MFT
  // accepts a mid-stream target change, then one sample per ~60 updates keeps
  // requested-vs-accepted visible without flooding the log.
  uint64_t set_rates_calls_ = 0;

  // Emitted-SPS report state: the first SPS always logs, and a later SPS logs
  // only when the triple actually changed (a reconfigure to a new geometry
  // re-derives the level). Bounded by construction -- the triple is stable, so
  // this cannot become a per-frame line.
  bool emitted_sps_logged_ = false;
  uint8_t emitted_sps_profile_ = 0;
  uint8_t emitted_sps_constraints_ = 0;
  uint8_t emitted_sps_level_ = 0;

  // The keyframe interval currently set on the MFT (0 = never set). Kept so
  // `SetRates` can tell whether a rate change has moved the scheduled interval
  // far enough to be worth re-setting. See the sizing rule in the .cpp.
  uint32_t applied_gop_frames_ = 0;
  // Exponential moving average of the measured INTRA frame size, seeded by the
  // first refresh seen and updated on every one after. This is the input the
  // duty rule wants: the estimated `bytes_per_pixel x pixels` was 3.07x too
  // conservative at 1920x1076 (930 kB assumed against 270-336 kB measured),
  // which capped an interval that needed 4s down to 10s and cost recovery
  // latency and prediction drift for nothing. 0 = nothing measured yet, fall
  // back to the estimate. A double so the estimate and the measurement share
  // one path.
  double intra_bytes_ema_ = 0.0;
  // Mean frame size of the PREVIOUS reference window, used as the reference for
  // the fallback intra-frame threshold (see ProcessOutput). 0 = no window yet,
  // in which case the running one below is used instead.
  uint32_t last_window_mean_bytes_ = 0;
  // The running reference window the fallback threshold is measured over.
  uint64_t window_bytes_sum_ = 0;
  uint32_t window_frame_count_ = 0;

  // Reused encoded-image scaffolding and H.264 bitstream parser for slice QP
  // reporting to WebRTC's QualityScaler (only touched on the encoder thread).
  EncodedImage encoded_image_;
  webrtc::H264BitstreamParser h264_bitstream_parser_;
};

}  // namespace webrtc

#endif  // WEBRTC_MF_H264_ENCODER_IMPL_H_
