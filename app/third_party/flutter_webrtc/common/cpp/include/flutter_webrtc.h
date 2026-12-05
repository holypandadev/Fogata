#ifndef PLUGINS_FLUTTER_WEBRTC_HXX
#define PLUGINS_FLUTTER_WEBRTC_HXX

#include "flutter_common.h"

#include <functional>
#include <memory>
#include <mutex>

#include "flutter_data_channel.h"
#include "flutter_media_stream.h"
#include "flutter_peerconnection.h"
#include "flutter_screen_capture.h"
#include "flutter_video_renderer.h"

#include "libwebrtc.h"
#include "rtc_logging.h"

namespace flutter_webrtc_plugin {

using namespace libwebrtc;

class FlutterWebRTCPlugin : public flutter::Plugin {
 public:
  virtual BinaryMessenger* messenger() = 0;

  virtual TextureRegistrar* textures() = 0;

  virtual TaskRunner* task_runner() = 0;
};

class FlutterWebRTC : public FlutterWebRTCBase,
                      public FlutterVideoRendererManager,
                      public FlutterMediaStream,
                      public FlutterPeerConnection,
                      public FlutterScreenCapture,
                      public FlutterDataChannel {
 public:
  FlutterWebRTC(FlutterWebRTCPlugin* plugin);
  virtual ~FlutterWebRTC();

  void HandleMethodCall(const MethodCallProxy& method_call,
                        std::unique_ptr<MethodResultProxy> result);

 private:
  // The calls themselves, once none waits for the audio worker (HandleMethodCall).
  void DispatchMethodCall(const MethodCallProxy& method_call,
                          std::unique_ptr<MethodResultProxy> result);

  // Fogata: asks for the cameras where they come through a portal (see
  // RTCVideoDevice::RequestCameraAccess), then runs [then] on the platform
  // thread, unless the plugin went meanwhile.
  void AskCameraAccess(std::function<void()> then);
  // Whether getUserMedia with [constraints] should ask for the cameras first.
  bool CameraToAskFor(const EncodableMap& constraints);

  // Fogata: runs [call] on sender_worker_ with [pc] and [track] held there and the
  // connection [uuid]'s calls waiting until it returns (flutter_webrtc_base.h); [call]
  // answers through a DeferredResult, given to [result] on the platform thread, then
  // or later (fogata_lane_answer.h).
  using LaneCall = std::function<void(RTCPeerConnection*, RTCMediaTrack*,
                                      std::unique_ptr<MethodResultProxy>)>;
  void OnConnectionLane(const std::string& name, const std::string& uuid,
                        scoped_refptr<RTCPeerConnection> pc,
                        scoped_refptr<RTCMediaTrack> track, LaneCall call,
                        std::unique_ptr<MethodResultProxy> result);

  // Fogata: getStats off the platform thread (stats_worker_), its answers waiting in
  // stats_readings_.
  void ReadStats(const std::string& uuid, const std::string& track_id,
                 scoped_refptr<RTCPeerConnection> pc,
                 std::unique_ptr<MethodResultProxy> result);

  void initLoggerCallback(RTCLoggingSeverity severity);
  RTCLoggingSeverity str2LogSeverity(std::string str);
};

}  // namespace flutter_webrtc_plugin

#endif  // PLUGINS_FLUTTER_WEBRTC_HXX
