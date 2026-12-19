#ifndef FLUTTER_WEBRTC_RTC_GET_USERMEDIA_HXX
#define FLUTTER_WEBRTC_RTC_GET_USERMEDIA_HXX

#include "flutter_common.h"
#include "flutter_webrtc_base.h"

namespace flutter_webrtc_plugin {

class FlutterMediaStream {
 public:
  FlutterMediaStream(FlutterWebRTCBase* base);

  void GetUserMedia(const EncodableMap& constraints,
                    std::unique_ptr<MethodResultProxy> result);

  // Fogata: what getUserMedia asks of the microphone, read on the platform thread
  // (ReadAudioAsk), and the microphone opened with it on the audio worker (GetUserAudio:
  // libwebrtc's calls only, no map of the plugin's; its track, also described in
  // [params]).
  struct AudioAsk {
    std::string source_id;
    std::string device_id;
    RTCAudioOptions options;
  };
  AudioAsk ReadAudioAsk(const EncodableValue& audio);
  static scoped_refptr<RTCAudioTrack> GetUserAudio(FlutterWebRTCBase* base,
                                                   AudioAsk ask,
                                                   scoped_refptr<RTCMediaStream> stream,
                                                   EncodableMap& params);

  // Fogata: false, with what to tell in [error], when a camera there is could
  // not be used (refused, or it did not start); a computer without a camera
  // gives a stream without a picture, as before.
  bool GetUserVideo(const EncodableMap& constraints,
                    scoped_refptr<RTCMediaStream> stream,
                    EncodableMap& params,
                    std::string* error);

  void GetSources(std::unique_ptr<MethodResultProxy> result);
  // Fogata: the audio inputs and outputs getSources lists, read off the platform thread.
  static EncodableList AudioSources(FlutterWebRTCBase* base);

  void SelectAudioOutput(const std::string& device_id,
                         std::unique_ptr<MethodResultProxy> result);

  void SelectAudioInput(const std::string& device_id,
                        std::unique_ptr<MethodResultProxy> result);

  void MediaStreamGetTracks(const std::string& stream_id,
                            std::unique_ptr<MethodResultProxy> result);

  void MediaStreamDispose(const std::string& stream_id,
                          std::unique_ptr<MethodResultProxy> result);

  void MediaStreamTrackSetEnable(const std::string& track_id,
                                 std::unique_ptr<MethodResultProxy> result);

  void MediaStreamTrackSwitchCamera(const std::string& track_id,
                                    std::unique_ptr<MethodResultProxy> result);

  void MediaStreamTrackDispose(const std::string& track_id,
                               std::unique_ptr<MethodResultProxy> result);

  void CreateLocalMediaStream(std::unique_ptr<MethodResultProxy> result);

  void OnDeviceChange();

 private:
  // Fogata: getUserMedia's microphone on the audio worker, and a local stream's or
  // track's dispose (the microphone's, a camera's, a shared screen's) on the release
  // worker (fogata_audio_worker.h); the maps change on the platform thread once each is
  // done.
  void OpenAudioOnWorker(const std::string& stream_id,
                         scoped_refptr<RTCMediaStream> stream,
                         AudioAsk ask,
                         EncodableMap params,
                         std::unique_ptr<MethodResultProxy> result);
  void DisposeStream(const std::string& stream_id,
                     scoped_refptr<RTCMediaStream> stream,
                     std::unique_ptr<MethodResultProxy> result);
  void DisposeTrack(const std::string& track_id,
                    scoped_refptr<RTCMediaTrack> track,
                    std::unique_ptr<MethodResultProxy> result);
  // Fogata: stops what feeds a local track, on the platform thread without waiting: its
  // stopper runs here, and its closer and camera capturer stop on the capture worker
  // (FlutterWebRTCBase::capture_worker_), where what they hold is let go of.
  void StopCaptureOf(const std::string& track_id);

  FlutterWebRTCBase* base_;
};

}  // namespace flutter_webrtc_plugin

#endif  // !FLUTTER_WEBRTC_RTC_GET_USERMEDIA_HXX
