#ifndef FLUTTER_WEBRTC_BASE_HXX
#define FLUTTER_WEBRTC_BASE_HXX

#include "flutter_common.h"
#include "fogata_answer_gate.h"
#include "fogata_audio_worker.h"
#include "fogata_deferred_result.h"
#include "fogata_denoise.h"
#include "fogata_parked_calls.h"
#include "fogata_stats_readings.h"
#include "fogata_track_owner.h"
#include "fogata_worker_fence.h"

#include <string.h>
#include <atomic>
#include <cstdint>
#include <functional>
#include <list>
#include <map>
#include <memory>
#include <mutex>

#include "libwebrtc.h"

#include "rtc_audio_device.h"
#include "rtc_audio_processing.h"
#include "rtc_desktop_device.h"
#include "rtc_dtmf_sender.h"
#include "rtc_media_stream.h"
#include "rtc_media_track.h"
#include "rtc_mediaconstraints.h"
#include "rtc_peerconnection.h"
#include "rtc_peerconnection_factory.h"
#include "rtc_video_device.h"

namespace flutter_webrtc_plugin {

using namespace libwebrtc;

class FlutterVideoRenderer;
class FlutterRTCDataChannelObserver;
class FlutterPeerConnectionObserver;

class FlutterWebRTCBase {
 public:
  friend class FlutterMediaStream;
  friend class FlutterPeerConnection;
  friend class FlutterVideoRendererManager;
  friend class FlutterDataChannel;
  friend class FlutterPeerConnectionObserver;
  friend class FlutterScreenCapture;
  enum ParseConstraintType { kMandatory, kOptional };

 public:
  FlutterWebRTCBase(BinaryMessenger* messenger,
                    TextureRegistrar* textures,
                    TaskRunner* task_runner);
  ~FlutterWebRTCBase();

  // Initializes WebRTC and creates the peer connection factory the first time
  // it is needed, applying the process global field trials that the
  // `initialize()` options ask for. Field trials are read when the factory is
  // created, so only the first call decides them; later calls are no-ops.
  void EnsureWebRTCInitialized(bool enable_warp = false,
                               bool zero_playout_delay = false);

  // Fogata: whether the connections that send a shared screen share one encoder of
  // it: the field trial EnsureWebRTCInitialized sets, as the environment decides it
  // (FOGATA_SHARED_SCREEN_ENCODE=off, or FOGATA_WEBRTC_FIELD_TRIALS in debug builds).
  static bool SharedScreenEncode();

  virtual scoped_refptr<RTCAudioProcessing> audio_processing() {
    EnsureWebRTCInitialized();
    return audio_processing_;
  }

  virtual scoped_refptr<RTCMediaTrack> MediaTrackForId(const std::string& id);

  // Fogata: the track `id` as the application holds it, `owner` being the track's own
  // peerConnectionId ("local" for this device's own tracks). For a connection, a track
  // it receives, else one it sends (a sender's track is held with its connection's id),
  // and nothing else: not this device's own track of that id, nor another connection's,
  // also once that connection is gone (TrackOfOwner, fogata_track_owner.h). A connection
  // that receives a track sent by another connection of this same application
  // (mic_test.dart's LevelLoop, which reads the microphone's level while alone in a
  // call) gets it under the same id: a received track is named after the sender's msid.
  // The plain lookup, local tracks first, then gave the microphone for the received
  // track, and muting the loop's playback disabled the microphone in every call until it
  // was opened again. "local", or no owner, is the plain lookup.
  //
  // What it gives must be held (a scoped_refptr) for as long as it is used: a track
  // found among the connection's receivers or senders is a wrapper libwebrtc's C++
  // wrapper makes for this one lookup, which nothing else keeps. Nor is it ever the
  // object another lookup of the same track gives: compare tracks by where they were
  // found, or by id, never by pointer.
  scoped_refptr<RTCMediaTrack> MediaTrackForId(const std::string& id,
                                               const std::string& owner);

  // Fogata: the track `id` the connection `owner` receives (its observer's list, then
  // its receivers), or null; held as MediaTrackForId's.
  scoped_refptr<RTCMediaTrack> ReceivedTrackForId(const std::string& id,
                                                  const std::string& owner);

  // Fogata: the track `id` the connection `owner` sends (its senders'), or null; held as
  // MediaTrackForId's.
  scoped_refptr<RTCMediaTrack> SentTrackForId(const std::string& id,
                                              const std::string& owner);

  // Fogata: records from the input at `index` of the list, whose id is `id` (for the
  // list's first entry, the system's default, nothing more is kept). WebRTC keeps only
  // the index, and on Linux it reads the list again each time it starts recording, so
  // once another input comes or goes the same index may be another microphone, or the
  // default one. The input the plugin asked for last is left as it is when it is asked
  // for again with nothing counted since (see input_changes_): WebRTC would stop a
  // recording running from it and start it again at once, which on PipeWire 1.0 leaves a
  // remapped or filtered source giving only silence.
  void SelectRecordingDevice(uint16_t index, const std::string& id);

  // Fogata: finds the chosen input in the list again and selects it at its new place,
  // after the list changed. While it is gone, the system's default is selected, as a
  // recording whose input goes away moves there by itself; it is taken again if it
  // comes back.
  void KeepRecordingDevice();

  // Fogata: keeps WebRTC's voice engine running from now until the plugin goes, with an
  // idle connection of its own; called once a connection has been made, so the engine
  // has started (made first, without a sound server it would end the application). The
  // engine stops when the last connection is freed, and the audio device with it: it
  // then lists no microphone and no speaker, forgets the ones chosen, and follows no
  // device plugged in or out, until a connection starts it again. On connect_worker_.
  void KeepVoiceEngine();

  // Fogata: turns the microphone's noise suppression on or off, from the next 10 ms.
  // The first call makes the suppressor with the table of functions at `api`, which the
  // application hands over; false if there is none to make it with.
  bool SuppressNoise(bool on, int64_t api);

  std::string GenerateUUID();

  RTCPeerConnection* PeerConnectionForId(const std::string& id);

  void RemovePeerConnectionForId(const std::string& id);

  void RemoveMediaTrackForId(const std::string& id);

  FlutterPeerConnectionObserver* PeerConnectionObserversForId(
      const std::string& id);

  void RemovePeerConnectionObserversForId(const std::string& id);

  scoped_refptr<RTCMediaStream> MediaStreamForId(
      const std::string& id,
      std::string ownerTag = std::string());

  void RemoveStreamForId(const std::string& id);

  bool ParseConstraints(const EncodableMap& constraints,
                        RTCConfiguration* configuration);

  scoped_refptr<RTCMediaConstraints> ParseMediaConstraints(
      const EncodableMap& constraints);

  bool ParseRTCConfiguration(const EncodableMap& map,
                             RTCConfiguration& configuration);

  scoped_refptr<RTCMediaTrack> MediaTracksForId(const std::string& id);

  void RemoveTracksForId(const std::string& id);

  EventChannelProxy* event_channel();

  libwebrtc::scoped_refptr<libwebrtc::RTCRtpSender> GetRtpSenderById(
      RTCPeerConnection* pc,
      std::string id);

  libwebrtc::scoped_refptr<libwebrtc::RTCRtpReceiver> GetRtpReceiverById(
      RTCPeerConnection* pc,
      std::string id);

 private:
  void ParseConstraints(const EncodableMap& src,
                        scoped_refptr<RTCMediaConstraints> mediaConstraints,
                        ParseConstraintType type = kMandatory);

  bool CreateIceServers(const EncodableList& iceServersArray,
                        IceServer* ice_servers);

 protected:
  bool webrtc_initialized_ = false;
  // Whether `enableWARP` was requested; peer connections created afterwards
  // default to DSCP marking. See EnsureWebRTCInitialized().
  bool warp_enabled_ = false;
  scoped_refptr<RTCPeerConnectionFactory> factory_;
  scoped_refptr<RTCAudioDevice> audio_device_;
  scoped_refptr<RTCVideoDevice> video_device_;
  scoped_refptr<RTCDesktopDevice> desktop_device_;
  scoped_refptr<RTCAudioProcessing> audio_processing_;
  RTCConfiguration configuration_;
  // Fogata: an idle connection of the plugin's own, made with the first connection and
  // kept until the plugin goes: see KeepVoiceEngine().
  scoped_refptr<RTCPeerConnection> voice_engine_keeper_;

  std::map<std::string, scoped_refptr<RTCPeerConnection>> peerconnections_;
  std::map<std::string, scoped_refptr<RTCMediaStream>> local_streams_;
  std::map<std::string, scoped_refptr<RTCMediaTrack>> local_tracks_;
  // Fogata: the received tracks added to each local stream, by the stream's id: not let
  // go of as this device's own when the stream is (ReceivedInStreams).
  ReceivedInStreams received_in_streams_;
  std::map<std::string, scoped_refptr<RTCVideoCapturer>> video_capturers_;
  // Fogata: stops what feeds a local track (the portal's screen capture) when the
  // track or its stream is disposed. Run on the platform thread, so it never waits:
  // what may wait goes in track_closers_.
  std::map<std::string, std::function<void()>> track_stoppers_;
  // Fogata: the rest of stopping a local track's capture, which may wait for the
  // capture's own thread (a desktop capturer's Stop, the portal's PipeWire stream let
  // go of): run on capture_worker_ when the track or its stream is disposed, after
  // its stopper (FlutterMediaStream::StopCaptureOf).
  std::map<std::string, std::function<void()>> track_closers_;
  // Fogata: sets how many frames a second a screen captured through the portal sends,
  // by its track.
  std::map<std::string, std::function<void(int)>> track_rates_;
  // Fogata: gives the encoders of a screen captured through the portal its last frame
  // again, by its track; false when there is none.
  std::map<std::string, std::function<bool()>> track_refreshers_;
  // Fogata: the input chosen, by id ("" for the system's default), which
  // KeepRecordingDevice follows.
  std::mutex recording_device_mutex_;
  std::string recording_device_id_;
  // Fogata: what the plugin last asked the audio device for: its place in the list and
  // its id ("" for the list's first entry, the system's default), which is not the
  // chosen one while that is gone and the default is asked for instead. The wrapper's
  // SetRecordingDevice does the work later, on WebRTC's network thread, and always
  // answers 0, so whether the audio device took it is not known here.
  uint16_t recording_device_index_ = 0;
  std::string recording_device_given_id_;
  bool recording_device_given_ = false;
  // Fogata: counted as each is told, before anything reads the list: a notice of Linux's
  // input watcher (a source added to or removed from the sound server, or the watcher
  // connected again), libwebrtc's own device change (on Linux only the sound server lost
  // and found again; on Windows a change of any endpoint, outputs too), and the voice
  // engine kept from its start on (its start selects the system's default, the default
  // communication device on Windows). `recording_device_given_at_` is the count when the
  // plugin last asked for an input; while it is still the count, asking for the same one
  // again is left out.
  std::atomic<uint64_t> input_changes_{0};
  uint64_t recording_device_given_at_ = 0;
  // Fogata: whether libwebrtc's log goes to standard error (FOGATA_WEBRTC_LOG), where the
  // plugin's own choices of input are told too.
  bool log_devices_ = false;
  // Fogata: the capture post-processing (the noise suppressor, once handed over, and a
  // mute's silence: fogata_denoise.h), set as libwebrtc starts. Never freed: libwebrtc
  // keeps a plain pointer to it for as long as the factory lives and cannot be given none.
  FogataCaptureProcessing* capture_processing_ = nullptr;
  std::map<int64_t, std::shared_ptr<FlutterVideoRenderer>> renders_;
  std::map<std::string, std::shared_ptr<FlutterRTCDataChannelObserver>>
      data_channel_observers_;
  std::map<std::string, std::shared_ptr<FlutterPeerConnectionObserver>>
      peerconnection_observers_;
  mutable std::mutex mutex_;

  void lock() { mutex_.lock(); }
  void unlock() { mutex_.unlock(); }

 protected:
  BinaryMessenger* messenger_;
  TaskRunner* task_runner_;
  TextureRegistrar* textures_;
  std::unique_ptr<EventChannelProxy> event_channel_;
  // Fogata: whether answers given from threads of their own (the sound server's checks,
  // a connection's additions on Windows) may still go out; FlutterWebRTC's destructor
  // closes it (fogata_answer_gate.h).
  std::shared_ptr<AnswerGate> answer_gate_ = std::make_shared<AnswerGate>();
  // Fogata: the threads of their own that hold libwebrtc's objects (a connection's
  // additions on Windows), which FlutterWebRTC's destructor waits for before libwebrtc
  // ends (fogata_worker_fence.h).
  std::shared_ptr<WorkerFence> worker_fence_ = std::make_shared<WorkerFence>();
  // Fogata: the microphone's calls into libwebrtc, run off the platform thread one after
  // the other (fogata_audio_worker.h), in two lanes: audio_worker_ opens (getUserMedia's
  // microphone, selectAudioInput) and release_worker_ lets go (an audio track's or
  // stream's dispose, a connection's close), so that a close that stalls holds up no
  // microphone opened after it. FlutterWebRTC's destructor closes both, after the answer
  // gate and before libwebrtc ends.
  AudioWorker audio_worker_;
  AudioWorker release_worker_;
  // Fogata: a camera's or a shared screen's capture stopped off the platform thread, in
  // a lane of its own (FlutterMediaStream::StopCaptureOf): stopping a capturer waits for
  // its thread (seconds on a loaded computer), and the track and stream let go of after
  // it, on release_worker_ as the microphone's, may wait for libwebrtc's signalling
  // thread and end the capturer there. A capture stop never waits behind a release that
  // stalls (a microphone's close), so a share or camera stopped stops capturing at once.
  // A desktop capturer's hold given back on the platform thread is let go of here too.
  // FlutterWebRTC's destructor closes it with the others.
  AudioWorker capture_worker_;
  // Fogata: a mute's calls off the platform thread, in a lane of their own: a sender's
  // track or parameters changed (rtpSenderReplaceTrack, rtpSenderSetTrack,
  // rtpSenderSetParameters), a channel's direction (rtpTransceiverSetDirection), a
  // connection's transceivers listed (getTransceivers, which the call reads before each
  // change, the senders' parameters with them) and the agreement after it (createOffer,
  // createAnswer, setLocalDescription, setRemoteDescription, addCandidate), all waiting
  // in libwebrtc for its signalling thread, which another connection's close can hold;
  // the connection is the lane's while it is in the call, so the calls naming it wait
  // and keep their order (FlutterWebRTC::OnConnectionLane). Such a change waits behind
  // no open, release or capture stop of the plugin's. And statistics readings, in a lane
  // of their own (stats_readings_). FlutterWebRTC's destructor closes both with the
  // others.
  AudioWorker sender_worker_;
  AudioWorker stats_worker_;
  // Fogata: the audio device lists read off the platform thread (getSources, the input
  // kept chosen as they change, an output chosen): each waits for the audio device
  // thread, which a sound server's start or reconnection can hold for seconds (wrapper
  // patch 32), and the window froze meanwhile. A lane of their own, so that they wait
  // behind no microphone being opened. FlutterWebRTC's destructor closes it with the
  // others.
  AudioWorker devices_worker_;
  // Fogata: a connection made off the platform thread (createPeerConnection, and the
  // voice engine's keeper with the first one): libwebrtc's factory makes it on its
  // signalling thread, which another connection's close can hold. FlutterWebRTC's
  // destructor closes it with the others.
  AudioWorker connect_worker_;
  // Fogata: libwebrtc's factory lists every connection it made (Create adds, Delete
  // removes) with no lock of its own; both are called under this one, from the
  // workers (connect_worker_, release_worker_) and as the plugin goes.
  std::mutex factory_lock_;
  // Fogata: the statistics readings waiting (fogata_stats_readings.h). Platform thread
  // only.
  StatsReadings<std::shared_ptr<MethodResultProxy>> stats_readings_;
  // Fogata: the streams and connections the audio worker has, and the method calls
  // waiting for them (fogata_parked_calls.h). Platform thread only.
  ParkedCalls<std::function<void()>> parked_calls_;


 public:
  // Fogata: how parked_calls_ names a stream and a connection.
  static std::string StreamKey(const std::string& id) { return "stream:" + id; }
  static std::string ConnectionKey(const std::string& id) {
    return "connection:" + id;
  }

 protected:
  // Fogata: runs [task] on the platform thread, later, unless the plugin went
  // meanwhile; from any thread (the audio worker's results).
  void OnPlatform(std::function<void()> task);

  // Fogata: what OnPlatform does, as a function that holds the plugin's gate and task
  // runner but not the plugin: for a callback libwebrtc may call after the plugin went
  // (a statistics reading's), which then runs nothing.
  std::function<void(std::function<void()>)> PlatformPoster();

  // Fogata: runs the method calls that waited for what the audio worker gave back.
  void RunParkedCalls();
};

}  // namespace flutter_webrtc_plugin

#endif  // !FLUTTER_WEBRTC_BASE_HXX
