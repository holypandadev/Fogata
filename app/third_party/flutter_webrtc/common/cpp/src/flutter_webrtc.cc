#include "flutter_webrtc.h"
#include "flutter_data_channel.h"
#include "flutter_utf8_sanitize.h"
#include "fogata_connection_lane.h"
#include "fogata_mic_silence.h"
#include "fogata_track_owner.h"
#include "task_runner.h"

#include "flutter_webrtc/flutter_web_r_t_c_plugin.h"

#include <chrono>
#include <iostream>
#include <optional>
#include <vector>
#ifdef __linux__
#include <future>
#include <thread>

#include "camera_access.h"
#include "desktop_session.h"
#include "input_name.h"
#include "input_watcher.h"
#include "output_keeper.h"
#include "silent_input.h"
#include "test_camera.h"
#ifdef HAVE_PIPEWIRE
#include "pipewire_apps_capturer.h"
#endif
#endif

namespace flutter_webrtc_plugin {

static EventChannelProxy* eventChannelProxy = nullptr;

// Fogata: how long the plugin, as it goes, waits for a connection's addition still
// running on a thread of its own: the first audio sender's set-up takes about 600 ms.
constexpr std::chrono::milliseconds kWorkerWaitLimit(2000);

FlutterWebRTC::FlutterWebRTC(FlutterWebRTCPlugin* plugin)
    : FlutterWebRTCBase::FlutterWebRTCBase(plugin->messenger(),
                                           plugin->textures(),
                                           plugin->task_runner()),
      FlutterVideoRendererManager::FlutterVideoRendererManager(this),
      FlutterMediaStream::FlutterMediaStream(this),
      FlutterPeerConnection::FlutterPeerConnection(this),
      FlutterScreenCapture::FlutterScreenCapture(this),
      FlutterDataChannel::FlutterDataChannel(this) {}

FlutterWebRTC::~FlutterWebRTC() {
  // A sound server check still running answers no more: its result's task
  // runner and channel go with the plugin.
  CloseGate(*answer_gate_);
  // Fogata: the microphone's calls on the audio and release workers: the one running on
  // each is waited for to its end, with no limit, and what each holds of libwebrtc's is
  // let go of there before libwebrtc ends (fogata_audio_worker.h). Their answers, given
  // through the gate closed above, are dropped.
  audio_worker_.Close();
  release_worker_.Close();
  // A sender's track changed, a connection's transceivers listed and a statistics
  // reading, the same way (sender_worker_, stats_worker_).
  sender_worker_.Close();
  stats_worker_.Close();
  // The audio device lists, the same way (devices_worker_).
  devices_worker_.Close();
  // A connection being made, the same way (connect_worker_).
  connect_worker_.Close();
  // A camera's or shared screen's capture stop, the same way (capture_worker_).
  capture_worker_.Close();
  // Fogata: a connection's addition still running on a thread of its own (Windows)
  // holds the connection and its track; libwebrtc ends after this
  // (~FlutterWebRTCBase), so it is waited for here. One still in its call after the
  // limit keeps them for good (fogata_worker_fence.h): the process is quitting.
  if (!worker_fence_->CloseAndWait(kWorkerWaitLimit)) {
    std::cerr << "[FlutterWebRTC] a connection's addition was still running after "
              << kWorkerWaitLimit.count() << " ms; what it holds is kept" << std::endl;
  }
  // Fogata: a connection still open as the application quits is closed, and told of its
  // observer no more, before the observer goes with this: libwebrtc kept a plain pointer
  // to it and still called it (audit 21-Dec, NA216).
  for (auto& [uuid, observer] : peerconnection_observers_) {
    auto open = peerconnections_.find(uuid);
    if (open == peerconnections_.end() || !open->second.get()) continue;
    open->second->Close();
    open->second->DeRegisterRTCPeerConnectionObserver();
    std::lock_guard<std::mutex> guard(factory_lock_);
    factory_->Delete(open->second);
  }
}

void FlutterWebRTC::AskCameraAccess(std::function<void()> then) {
  std::shared_ptr<AnswerGate> gate = answer_gate_;
  TaskRunner* runner = task_runner_;
  auto next = std::make_shared<std::function<void()>>(std::move(then));
  // Told on the thread that learns the outcome (GLib's main loop or PipeWire's),
  // maybe at once: the rest runs later, from the platform thread's loop.
  video_device_->RequestCameraAccess(
      [gate, runner, next](RTCVideoDevice::CameraAccess) {
        std::lock_guard<std::mutex> guard(gate->lock);
        if (!gate->open) return;
        runner->EnqueueTask([gate, next] {
          {
            std::lock_guard<std::mutex> guard(gate->lock);
            if (!gate->open) return;
          }
          (*next)();
        });
      });
}

bool FlutterWebRTC::CameraToAskFor(const EncodableMap& constraints) {
  auto it = constraints.find(EncodableValue("video"));
  if (it == constraints.end() ||
      !((TypeIs<bool>(it->second) && GetValue<bool>(it->second)) ||
        TypeIs<EncodableMap>(it->second))) {
    return false;
  }
#ifdef __linux__
  // Tests with the made-up camera never ask.
  if (TestCamera::Wanted()) return false;
#endif
  switch (video_device_->GetCameraAccess()) {
    case RTCVideoDevice::kCameraAccessNotAsked:
    case RTCVideoDevice::kCameraAccessAsking:
    // Asked again: the person may have allowed it since, or the portal come.
    case RTCVideoDevice::kCameraAccessDenied:
    case RTCVideoDevice::kCameraAccessUnavailable:
      return true;
    default:
      return false;
  }
}

namespace {

// Fogata: a method call kept to run later (fogata_parked_calls.h): its name and a copy
// of its arguments.
class KeptCall : public MethodCallProxy {
 public:
  explicit KeptCall(const MethodCallProxy& call) : name_(call.method_name()) {
    if (call.arguments() != nullptr) arguments_ = *call.arguments();
  }
  const std::string& method_name() const override { return name_; }
  const EncodableValue* arguments() const override {
    return arguments_ ? &*arguments_ : nullptr;
  }

 private:
  std::string name_;
  std::optional<EncodableValue> arguments_;
};

// Fogata: what a call names that the audio worker may have: its stream (streamId, each
// of streamIds) and its connection (peerConnectionId).
std::vector<std::string> NamedObjects(const MethodCallProxy& call) {
  std::vector<std::string> keys;
  const EncodableValue* arguments = call.arguments();
  if (arguments == nullptr || !TypeIs<EncodableMap>(*arguments)) return keys;
  const EncodableMap& params = GetValue<EncodableMap>(*arguments);
  auto text = [&](const char* name) {
    auto it = params.find(EncodableValue(name));
    if (it == params.end() || !TypeIs<std::string>(it->second)) return std::string();
    return GetValue<std::string>(it->second);
  };
  const std::string stream = text("streamId");
  if (!stream.empty()) keys.push_back(FlutterWebRTCBase::StreamKey(stream));
  auto streams = params.find(EncodableValue("streamIds"));
  if (streams != params.end() && TypeIs<EncodableList>(streams->second)) {
    for (const auto& id : GetValue<EncodableList>(streams->second)) {
      if (TypeIs<std::string>(id) && !GetValue<std::string>(id).empty()) {
        keys.push_back(FlutterWebRTCBase::StreamKey(GetValue<std::string>(id)));
      }
    }
  }
  // "local" names this device's own tracks, never a connection.
  const std::string connection = text("peerConnectionId");
  if (!connection.empty() && connection != "local") {
    keys.push_back(FlutterWebRTCBase::ConnectionKey(connection));
  }
  return keys;
}

}  // namespace

void FlutterWebRTC::OnConnectionLane(const std::string& name,
                                     const std::string& uuid,
                                     scoped_refptr<RTCPeerConnection> pc,
                                     scoped_refptr<RTCMediaTrack> track,
                                     LaneCall call,
                                     std::unique_ptr<MethodResultProxy> result) {
  // What the lane borrows, let go of there (fogata_connection_lane.h).
  struct Held {
    scoped_refptr<RTCPeerConnection> pc;
    scoped_refptr<RTCMediaTrack> track;
  };
  auto held = std::make_shared<Held>();
  held->pc = pc;
  held->track = track;
  std::shared_ptr<MethodResultProxy> answer(std::move(result));
  auto lane_call = std::make_shared<LaneCall>(std::move(call));
  OnLane<Outcome, Held>(
      sender_worker_, parked_calls_, name, ConnectionKey(uuid), std::move(held),
      [lane_call](Held& lent, std::function<void(Outcome)> told) {
        (*lane_call)(lent.pc.get(), lent.track.get(),
                     std::make_unique<DeferredResult>(std::move(told)));
      },
      [answer](const Outcome& outcome) { outcome.Give(*answer); },
      [this](std::function<void()> task) { OnPlatform(std::move(task)); },
      PlatformPoster(), [this]() { RunParkedCalls(); });
}

void FlutterWebRTC::ReadStats(const std::string& uuid,
                              const std::string& track_id,
                              scoped_refptr<RTCPeerConnection> pc,
                              std::unique_ptr<MethodResultProxy> result) {
  struct Held {
    scoped_refptr<RTCPeerConnection> pc;
  };
  auto held = std::make_shared<Held>();
  held->pc = pc;
  // libwebrtc answers a reading on its signalling thread, maybe after the plugin went:
  // the answer goes through the gate, and only then reaches the plugin.
  ReadOnStatsLane<Outcome, std::shared_ptr<MethodResultProxy>, Held>(
      stats_readings_, stats_worker_, uuid, track_id,
      std::shared_ptr<MethodResultProxy>(std::move(result)), std::move(held),
      [this, track_id](Held& lent, std::function<void(Outcome)> told) {
        GetStats(track_id, lent.pc.get(),
                 std::make_unique<DeferredResult>(std::move(told)));
      },
      [](const std::shared_ptr<MethodResultProxy>& waiting, const Outcome& outcome) {
        outcome.Give(*waiting);
      },
      [](const std::shared_ptr<MethodResultProxy>& waiting, const std::string& why) {
        waiting->Error("getStatsFailed", why);
      },
      PlatformPoster());
}

void FlutterWebRTC::HandleMethodCall(
    const MethodCallProxy& method_call,
    std::unique_ptr<MethodResultProxy> result) {
  // Fogata: a call naming a stream or connection the audio worker has waits for it
  // (fogata_parked_calls.h). A mute never waits: it reaches only the track, which the
  // worker never changes (FOGATA.md, "The microphone off the platform thread", says
  // what it can still wait for inside libwebrtc).
  // A statistics reading never waits either: ReadStats answers it, at once for a
  // connection being closed, and with at most StatsReadings::kMaxWaiting answers waiting
  // for one reading (fogata_stats_readings.h), whatever the lane or a close holds.
  if (method_call.method_name() != "mediaStreamTrackSetEnable" &&
      method_call.method_name() != "getStats") {
    std::vector<std::string> keys = NamedObjects(method_call);
    if (!keys.empty() && parked_calls_.MustWait(keys)) {
      auto call = std::make_shared<KeptCall>(method_call);
      auto answer = std::make_shared<std::unique_ptr<MethodResultProxy>>(
          std::move(result));
      parked_calls_.Park(std::move(keys), [this, call, answer]() {
        DispatchMethodCall(*call, std::move(*answer));
      });
      return;
    }
  }
  DispatchMethodCall(method_call, std::move(result));
}

void FlutterWebRTC::DispatchMethodCall(
    const MethodCallProxy& method_call,
    std::unique_ptr<MethodResultProxy> result) {
  if (method_call.method_name().compare("initialize") == 0) {
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const EncodableMap options = findMap(params, "options");
    std::string severityStr = findString(options, "logSeverity");
    if (severityStr.empty() == false) {
      RTCLoggingSeverity severity = str2LogSeverity(severityStr);
      initLoggerCallback(severity);
    }
    // The field trials `enableWARP` and `zeroPlayoutDelay` turn on are read
    // when the peer connection factory is created, so the factory is built
    // here rather than in the constructor.
    EnsureWebRTCInitialized(findBoolean(options, "enableWARP"),
                            findBoolean(options, "zeroPlayoutDelay"));
    result->Success();
    return;
  }

  // Everything below needs the factory. If the Dart side never called
  // initialize() with options, fall back to the default field trials.
  EnsureWebRTCInitialized();

  if (method_call.method_name().compare("createPeerConnection") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const EncodableMap configuration = findMap(params, "configuration");
    const EncodableMap constraints = findMap(params, "constraints");
    CreateRTCPeerConnection(configuration, constraints, std::move(result));
  } else if (method_call.method_name().compare("getUserMedia") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const EncodableMap constraints = findMap(params, "constraints");
    if (CameraToAskFor(constraints)) {
      // Fogata: the system asks the person (once) before the cameras are listed.
      auto answer = std::make_shared<std::unique_ptr<MethodResultProxy>>(
          std::move(result));
      AskCameraAccess([this, constraints, answer]() {
        GetUserMedia(constraints, std::move(*answer));
      });
      return;
    }
    GetUserMedia(constraints, std::move(result));
#ifdef __linux__
  } else if (method_call.method_name().compare("fogataCameraAccess") == 0) {
    // Fogata: how the cameras are reached ("direct") or, through the Camera
    // portal, whether they were granted ("notAsked", "asking", "granted",
    // "denied", "unavailable"); with `request`, asked for first, which may show
    // the system's question.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const EncodableValue request = findEncodableValue(params, "request");
    std::shared_ptr<MethodResultProxy> answer(std::move(result));
    auto tell = [this, answer]() {
      answer->Success(EncodableValue(
          std::string(CameraAccessName(video_device_->GetCameraAccess()))));
    };
    if (TypeIs<bool>(request) && GetValue<bool>(request) &&
        video_device_->GetCameraAccess() !=
            RTCVideoDevice::kCameraAccessGranted) {
      AskCameraAccess(tell);
    } else {
      tell();
    }
#endif
  } else if (method_call.method_name().compare("getDisplayMedia") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const EncodableMap constraints = findMap(params, "constraints");

    GetDisplayMedia(constraints, std::move(result));
  } else if (method_call.method_name().compare("fogataForgetSources") == 0) {
    // Fogata: the screens and windows listed for the picker, with their pictures.
    ForgetDesktopSources();
    result->Success();
  } else if (method_call.method_name().compare("getDesktopSources") == 0) {
    // types: ["screen", "window"]
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Bad arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const EncodableList types = findList(params, "types");
    if (types.empty()) {
      result->Error("Bad Arguments", "Types is required");
      return;
    }
    GetDesktopSources(types, std::move(result));
  } else if (method_call.method_name().compare("updateDesktopSources") == 0) {
    // types: ["screen", "window"]
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Bad arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const EncodableList types = findList(params, "types");
    if (types.empty()) {
      result->Error("Bad Arguments", "Types is required");
      return;
    }
    UpdateDesktopSources(types, std::move(result));
  } else if (method_call.method_name().compare("getDesktopSourceThumbnail") ==
             0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Bad arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    std::string sourceId = findString(params, "sourceId");
    if (sourceId.empty()) {
      result->Error("Bad Arguments", "Incorrect sourceId");
      return;
    }
    const EncodableMap thumbnailSize = findMap(params, "thumbnailSize");
    if (!thumbnailSize.empty()) {
      int width = 0;
      int height = 0;
      GetDesktopSourceThumbnail(sourceId, width, height, std::move(result));
    } else {
      result->Error("Bad Arguments", "Bad arguments received");
    }
  } else if (method_call.method_name().compare("getSources") == 0) {
    GetSources(std::move(result));
  } else if (method_call.method_name().compare("selectAudioInput") == 0) {
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string deviceId = findString(params, "deviceId");
    SelectAudioInput(deviceId, std::move(result));
#ifdef __linux__
  } else if (method_call.method_name().compare("fogataWaylandSession") == 0) {
    // Fogata: whether GTK draws on a Wayland display, where the screen is shared through
    // the system's own dialog and libwebrtc is asked for no list.
    result->Success(EncodableValue(WaylandSession()));
#endif
  } else if (method_call.method_name().compare("fogataCounts") == 0) {
    // Fogata: how many of each thing the plugin holds, for tests that check nothing is
    // kept once let go of (tools/call-lab/mic.sh devices). Only counts.
    auto count = [](size_t n) { return EncodableValue(static_cast<int64_t>(n)); };
    EncodableMap counts;
    counts[EncodableValue("connections")] = count(peerconnections_.size());
    counts[EncodableValue("observers")] = count(peerconnection_observers_.size());
    counts[EncodableValue("streams")] = count(local_streams_.size());
    counts[EncodableValue("tracks")] = count(local_tracks_.size());
    counts[EncodableValue("capturers")] = count(video_capturers_.size());
    counts[EncodableValue("stoppers")] = count(track_stoppers_.size());
    counts[EncodableValue("closers")] = count(track_closers_.size());
    counts[EncodableValue("renderers")] = count(RendererCount());
    counts[EncodableValue("dataChannels")] = count(data_channel_observers_.size());
    result->Success(EncodableValue(counts));
  } else if (method_call.method_name().compare("fogataScreenFps") == 0) {
    // Fogata: how many frames a second a screen captured through the portal sends;
    // false for any other track.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    auto rate = track_rates_.find(findString(params, "trackId"));
    const int fps = findInt(params, "fps");
    if (rate == track_rates_.end() || fps <= 0) {
      result->Success(EncodableValue(false));
    } else {
      rate->second(fps);
      result->Success(EncodableValue(true));
    }
  } else if (method_call.method_name().compare("fogataSharedScreenEncode") == 0) {
    // Fogata: whether the connections that send a shared screen share one encoder of
    // it (FOGATA.md, "One encode of a shared screen"). The library has it: the ini
    // pins the version that does.
    result->Success(EncodableValue(SharedScreenEncode()));
  } else if (method_call.method_name().compare("fogataScreenRefresh") == 0) {
    // Fogata: gives the encoders of a screen captured through the portal its last frame
    // again (one that stays still gives no new one); false for any other track, whose
    // capture gives frames all the time.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    auto refresh = track_refreshers_.find(findString(params, "trackId"));
    result->Success(EncodableValue(refresh != track_refreshers_.end() &&
                                   refresh->second()));
  } else if (method_call.method_name().compare("fogataNoiseSuppression") == 0) {
    // Fogata: the microphone's noise suppression on or off (`on`), with the table of
    // functions it runs (`api`, needed the first time); false if it cannot run.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    result->Success(EncodableValue(
        SuppressNoise(findBoolean(params, "on"), findLongInt(params, "api"))));
  } else if (method_call.method_name().compare("fogataNewCall") == 0) {
    // Fogata: a call starts; a silence it asked for before is applied now
    // (fogata_mic_silence.h).
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    MicSilence::Shared().NewCall(findLongInt(params, "call"));
    result->Success();
  } else if (method_call.method_name().compare("fogataCallEnded") == 0) {
    // Fogata: the call is over, if it is the current one (fogata_mic_silence.h).
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    MicSilence::Shared().CallEnded(findLongInt(params, "call"));
    result->Success();
  } else if (method_call.method_name().compare("fogataMicSilence") == 0) {
    // Fogata: a mute's silence, where the application cannot reach FogataMicSilenceSet
    // (fogata_mic_silence.cc) directly; it then waits its turn on the platform thread.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    MicSilence::Shared().Set(findBoolean(params, "silent"),
                             findLongInt(params, "call"));
    result->Success();
  } else if (method_call.method_name().compare("fogataMicSilenceHold") == 0) {
    // Fogata: FogataMicSilenceHold the same way.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    MicSilence::Shared().Hold(findBoolean(params, "held"),
                              findLongInt(params, "call"));
    result->Success();
#ifdef __linux__
  } else if (method_call.method_name().compare("fogataSilentInput") == 0) {
    // Fogata: the "Fogata silence" input, made or removed. Off the platform
    // thread, as making it waits up to 2 s for PipeWire's answer and a stalled
    // server froze the window as a share started; one request after the other,
    // in the order asked, so an "off" is never overtaken by the "on" before it.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const EncodableValue on_value = findEncodableValue(params, "on");
    const bool on = TypeIs<bool>(on_value) && GetValue<bool>(on_value);
    std::shared_ptr<MethodResultProxy> answer(std::move(result));
    std::shared_ptr<AnswerGate> gate = answer_gate_;
    SilentInput::Ask(on, [answer, gate](bool made) {
      // Only while the plugin is there, as for fogataSoundServer below.
      std::lock_guard<std::mutex> guard(gate->lock);
      if (gate->open) answer->Success(EncodableValue(made));
    });
  } else if (method_call.method_name().compare("fogataSoundServer") == 0) {
    // Fogata: whether a sound server answers ("ready"), there is none ("none"),
    // it did not answer in time ("timeout") or this cannot tell ("unknown"),
    // before a call starts the voice engine,
    // which ends the process without one. Checked on a thread of its own, as it
    // may wait 5 s; the result answers on the platform thread (its proxy posts
    // there).
    std::shared_ptr<MethodResultProxy> answer(std::move(result));
    std::shared_ptr<AnswerGate> gate = answer_gate_;
    std::thread([answer, gate]() {
      const char* word = "unknown";
      switch (InputWatcher::CheckServer(5)) {
        case InputWatcher::Server::kReady:
          word = "ready";
          break;
        case InputWatcher::Server::kNone:
          word = "none";
          break;
        case InputWatcher::Server::kTimeout:
          word = "timeout";
          break;
        case InputWatcher::Server::kUnknown:
          break;
      }
      // Only while the plugin is there; it waits on the lock while this queues
      // the answer.
      std::lock_guard<std::mutex> guard(gate->lock);
      if (gate->open) answer->Success(EncodableValue(std::string(word)));
    }).detach();
  } else if (method_call.method_name().compare("fogataScreenSoundServer") == 0) {
    // Fogata: whether a shared screen can take the other applications' sound
    // here: "pipewire" when this build has PipeWire and its server takes a
    // connection, "none" otherwise (a shared screen then goes without sound, see
    // loopback_capturer_factory.cc), so the application can say why. On a thread
    // of its own, as connecting may wait; answered as fogataSoundServer is.
    std::shared_ptr<MethodResultProxy> answer(std::move(result));
    std::shared_ptr<AnswerGate> gate = answer_gate_;
    std::thread([answer, gate]() {
#ifdef HAVE_PIPEWIRE
      const bool reachable = PipeWireAppsCapturer::Reachable();
#else
      const bool reachable = false;
#endif
      std::lock_guard<std::mutex> guard(gate->lock);
      if (gate->open) {
        answer->Success(EncodableValue(std::string(reachable ? "pipewire" : "none")));
      }
    }).detach();
  } else if (method_call.method_name().compare("fogataSoundsTo") == 0) {
    // Fogata: every sound of the application to the output `deviceId` (as
    // getSources names it), outside a call too; the first, the system's default,
    // or one not listed leaves them on the default. On the devices' lane, as
    // selectAudioOutput: the list waits for the audio device thread, which a
    // sound server's start or reconnection holds for seconds, and the window
    // does not.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string deviceId = findString(params, "deviceId");
    std::shared_ptr<MethodResultProxy> answer(std::move(result));
    FlutterWebRTC* base = this;
    devices_worker_.Post("fogataSoundsTo", [base, deviceId, answer]() {
      char name[RTCAudioDevice::kAdmMaxDeviceNameSize + 1] = {0};
      char guid[RTCAudioDevice::kAdmMaxGuidSize + 1] = {0};
      std::string output;
      const int count = base->audio_device_->PlayoutDevices();
      for (int i = 1; i < count && !deviceId.empty() && output.empty(); i++) {
        name[0] = guid[0] = 0;
        if (base->audio_device_->PlayoutDeviceName(static_cast<uint16_t>(i),
                                                   name, guid) != 0) {
          continue;
        }
        const std::string id =
            SanitizeUtf8ForFlutter(guid[0] != 0 ? guid : name);
        if (id == deviceId) output = name;
      }
      OutputKeeper::SendTo(output);
      base->OnPlatform([answer]() { answer->Success(EncodableValue(true)); });
    });
  } else if (method_call.method_name().compare("fogataInputName") == 0) {
    // Fogata: the sound server's name of the input `deviceId` (as getSources names it),
    // which the application opens itself to record a voice message; empty if unknown.
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    result->Success(EncodableValue(InputName(findString(params, "deviceId"))));
#endif
  } else if (method_call.method_name().compare("selectAudioOutput") == 0) {
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string deviceId = findString(params, "deviceId");
    SelectAudioOutput(deviceId, std::move(result));
  } else if (method_call.method_name().compare("mediaStreamGetTracks") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string streamId = findString(params, "streamId");
    MediaStreamGetTracks(streamId, std::move(result));
  } else if (method_call.method_name().compare("createOffer") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap constraints = findMap(params, "constraints");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("createOfferFailed",
                    "createOffer() peerConnection is null");
      return;
    }
    // Fogata: off the platform thread, in the sender lane (flutter_webrtc_base.h): a
    // mute's steps (its senders' encodings and channels' directions changed, then the
    // offer that agrees them) never freeze the window while another connection's close
    // holds libwebrtc's signalling thread. The answer may come later, from that thread
    // (fogata_lane_answer.h).
    OnConnectionLane(
        "createOffer", peerConnectionId, pc, nullptr,
        [this, constraints](RTCPeerConnection* connection, RTCMediaTrack*,
                            std::unique_ptr<MethodResultProxy> answer) {
          CreateOffer(constraints, connection, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("createAnswer") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap constraints = findMap(params, "constraints");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("createAnswerFailed",
                    "createAnswer() peerConnection is null");
      return;
    }
    // Fogata: in the sender lane, as createOffer.
    OnConnectionLane(
        "createAnswer", peerConnectionId, pc, nullptr,
        [this, constraints](RTCPeerConnection* connection, RTCMediaTrack*,
                            std::unique_ptr<MethodResultProxy> answer) {
          CreateAnswer(constraints, connection, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("addStream") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string streamId = findString(params, "streamId");
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    scoped_refptr<RTCMediaStream> stream = MediaStreamForId(streamId);
    if (!stream) {
      result->Error("addStreamFailed", "addStream() stream not found!");
      return;
    }
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("addStreamFailed", "addStream() peerConnection is null");
      return;
    }
    pc->AddStream(stream);
    result->Success();
  } else if (method_call.method_name().compare("removeStream") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string streamId = findString(params, "streamId");
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    scoped_refptr<RTCMediaStream> stream = MediaStreamForId(streamId);
    if (!stream) {
      result->Error("removeStreamFailed", "removeStream() stream not found!");
      return;
    }
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("removeStreamFailed",
                    "removeStream() peerConnection is null");
      return;
    }
    pc->RemoveStream(stream);
    result->Success();
  } else if (method_call.method_name().compare("setLocalDescription") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap constraints = findMap(params, "description");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("setLocalDescriptionFailed",
                    "setLocalDescription() peerConnection is null");
      return;
    }

    SdpParseError error;
    scoped_refptr<RTCSessionDescription> description =
        RTCSessionDescription::Create(findString(constraints, "type").c_str(),
                                      findString(constraints, "sdp").c_str(),
                                      &error);

    if (description.get() != nullptr) {
      // Fogata: in the sender lane, as createOffer.
      OnConnectionLane(
          "setLocalDescription", peerConnectionId, pc, nullptr,
          [this, description](RTCPeerConnection* connection, RTCMediaTrack*,
                              std::unique_ptr<MethodResultProxy> answer) {
            SetLocalDescription(description.get(), connection, std::move(answer));
          },
          std::move(result));
    } else {
      result->Error("setLocalDescriptionFailed", "Invalid type or sdp");
    }
  } else if (method_call.method_name().compare("setRemoteDescription") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap constraints = findMap(params, "description");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("setRemoteDescriptionFailed",
                    "setRemoteDescription() peerConnection is null");
      return;
    }

    SdpParseError error;
    scoped_refptr<RTCSessionDescription> description =
        RTCSessionDescription::Create(findString(constraints, "type").c_str(),
                                      findString(constraints, "sdp").c_str(),
                                      &error);

    if (description.get() != nullptr) {
      // Fogata: in the sender lane, as createOffer.
      OnConnectionLane(
          "setRemoteDescription", peerConnectionId, pc, nullptr,
          [this, description](RTCPeerConnection* connection, RTCMediaTrack*,
                              std::unique_ptr<MethodResultProxy> answer) {
            SetRemoteDescription(description.get(), connection, std::move(answer));
          },
          std::move(result));
    } else {
      result->Error("setRemoteDescriptionFailed", "Invalid type or sdp");
    }
  } else if (method_call.method_name().compare("addCandidate") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap constraints = findMap(params, "candidate");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("addCandidateFailed",
                    "addCandidate() peerConnection is null");
      return;
    }

    SdpParseError error;
    std::string candidate = findString(constraints, "candidate");
    if (candidate.empty()) {
      // received the end-of-candidates
      result->Success();
      return;
    }
    int sdpMLineIndex = findInt(constraints, "sdpMLineIndex");
    scoped_refptr<RTCIceCandidate> rtc_candidate = RTCIceCandidate::Create(
        candidate.c_str(), findString(constraints, "sdpMid").c_str(),
        sdpMLineIndex == -1 ? 0 : sdpMLineIndex, &error);

    if (rtc_candidate.get() != nullptr) {
      // Fogata: in the sender lane, as createOffer, after the descriptions set before it.
      OnConnectionLane(
          "addCandidate", peerConnectionId, pc, nullptr,
          [this, rtc_candidate](RTCPeerConnection* connection, RTCMediaTrack*,
                                std::unique_ptr<MethodResultProxy> answer) {
            AddIceCandidate(rtc_candidate.get(), connection, std::move(answer));
          },
          std::move(result));
    } else {
      result->Error("addCandidateFailed", "Invalid candidate");
    }
  } else if (method_call.method_name().compare("getStats") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const std::string track_id = findString(params, "trackId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getStatsFailed", "getStats() peerConnection is null");
      return;
    }
    // Fogata: off the platform thread (fogata_stats_readings.h).
    ReadStats(peerConnectionId, track_id, pc, std::move(result));
  } else if (method_call.method_name().compare("createDataChannel") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("createDataChannelFailed",
                    "createDataChannel() peerConnection is null");
      return;
    }

    const std::string label = findString(params, "label");
    const EncodableMap dataChannelDict = findMap(params, "dataChannelDict");

    CreateDataChannel(peerConnectionId, label, dataChannelDict, pc,
                      std::move(result));
  } else if (method_call.method_name().compare("dataChannelSend") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("dataChannelSendFailed",
                    "dataChannelSend() peerConnection is null");
      return;
    }

    const std::string dataChannelId = findString(params, "dataChannelId");
    const std::string type = findString(params, "type");
    const EncodableValue data = findEncodableValue(params, "data");
    RTCDataChannel* data_channel = DataChannelForId(dataChannelId);
    if (data_channel == nullptr) {
      result->Error("dataChannelSendFailed",
                    "dataChannelSend() data_channel is null");
      return;
    }
    DataChannelSend(data_channel, type, data, std::move(result));
  } else if (method_call.method_name().compare(
                 "dataChannelGetBufferedAmount") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("dataChannelGetBufferedAmountFailed",
                    "dataChannelGetBufferedAmount() peerConnection is null");
      return;
    }

    const std::string dataChannelId = findString(params, "dataChannelId");
    RTCDataChannel* data_channel = DataChannelForId(dataChannelId);
    if (data_channel == nullptr) {
      result->Error("dataChannelGetBufferedAmountFailed",
                    "dataChannelGetBufferedAmount() data_channel is null");
      return;
    }
    DataChannelGetBufferedAmount(data_channel, std::move(result));
  } else if (method_call.method_name().compare("dataChannelClose") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("dataChannelCloseFailed",
                    "dataChannelClose() peerConnection is null");
      return;
    }

    const std::string dataChannelId = findString(params, "dataChannelId");
    RTCDataChannel* data_channel = DataChannelForId(dataChannelId);
    if (data_channel == nullptr) {
      result->Error("dataChannelCloseFailed",
                    "dataChannelClose() data_channel is null");
      return;
    }
    DataChannelClose(data_channel, dataChannelId, std::move(result));
  } else if (method_call.method_name().compare("streamDispose") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string stream_id = findString(params, "streamId");
    // Fogata: a stream a connection received goes with that connection; its id never
    // stands for this device's own stream of the same id (fogata_track_owner.h).
    if (OwnedByConnection(findString(params, "ownerTag"))) {
      result->Success();
      return;
    }
    MediaStreamDispose(stream_id, std::move(result));
  } else if (method_call.method_name().compare("mediaStreamTrackSetEnable") ==
             0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string track_id = findString(params, "trackId");
    const EncodableValue enable = findEncodableValue(params, "enabled");
    // Fogata: by its owner, so a local track never stands for a received one. Held
    // while it is used: a track found among the connection's own receivers or senders
    // is a wrapper made for this lookup, which nothing else keeps.
    scoped_refptr<RTCMediaTrack> track =
        MediaTrackForId(track_id, findString(params, "peerConnectionId"));
    if (track != nullptr) {
      track->set_enabled(GetValue<bool>(enable));
    }
    result->Success();
  } else if (method_call.method_name().compare("trackDispose") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string track_id = findString(params, "trackId");
    // Fogata: by its owner. A track a connection received goes with that connection,
    // and its id never stops this device's own track of the same id (a camera, a shared
    // screen); a sender's track, held with its connection's id, is this device's own
    // and is let go of as before. Decided by where the id is found, not by comparing
    // the track found with local_tracks_' (a sender's track is a new wrapper each time,
    // never that object: DisposesLocalTrack, fogata_track_owner.h).
    const std::string owner = findString(params, "peerConnectionId");
    if (OwnedByConnection(owner) &&
        !DisposesLocalTrack(owner,
                            ReceivedTrackForId(track_id, owner) != nullptr,
                            SentTrackForId(track_id, owner) != nullptr)) {
      result->Success();
      return;
    }
    MediaStreamTrackDispose(track_id, std::move(result));
  } else if (method_call.method_name().compare("restartIce") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("restartIceFailed", "restartIce() peerConnection is null");
      return;
    }
    pc->RestartIce();
    result->Success();
  } else if (method_call.method_name().compare("peerConnectionClose") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("peerConnectionCloseFailed",
                    "peerConnectionClose() peerConnection is null");
      return;
    }
    RTCPeerConnectionClose(pc, peerConnectionId, std::move(result));
  } else if (method_call.method_name().compare("peerConnectionDispose") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    // Fogata: closed first, the connection is no longer listed (close lets go of
    // it), but its observer still is, holding it and its event channel: found
    // through the observer, both go now instead of staying until the app quits.
    if (pc == nullptr) {
      if (FlutterPeerConnectionObserver* observer =
              PeerConnectionObserversForId(peerConnectionId)) {
        pc = observer->peerconnection();
      }
    }
    if (pc == nullptr) {
      result->Success();
      return;
    }
    RTCPeerConnectionDispose(pc, peerConnectionId, std::move(result));
  } else if (method_call.method_name().compare("createVideoRenderer") == 0) {
    CreateVideoRendererTexture(std::move(result));
  } else if (method_call.method_name().compare("videoRendererDispose") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    int64_t texture_id = findLongInt(params, "textureId");
    VideoRendererDispose(texture_id, std::move(result));
  } else if (method_call.method_name().compare("videoRendererSetSrcObject") ==
             0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string stream_id = findString(params, "streamId");
    int64_t texture_id = findLongInt(params, "textureId");
    const std::string owner_tag = findString(params, "ownerTag");
    const std::string track_id = findString(params, "trackId");

    VideoRendererSetSrcObject(texture_id, stream_id, owner_tag, track_id);
    result->Success();
  } else if (method_call.method_name().compare(
                 "mediaStreamTrackSwitchCamera") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string track_id = findString(params, "trackId");
    MediaStreamTrackSwitchCamera(track_id, std::move(result));
  } else if (method_call.method_name().compare("setVolume") == 0) {
    auto args = method_call.arguments();
    if (!args) {
      result->Error("Bad Arguments", "setVolume() Null arguments received");
      return;
    }

    const EncodableMap params = GetValue<EncodableMap>(*args);
    const std::string trackId = findString(params, "trackId");
    const std::optional<double> volume = maybeFindDouble(params, "volume");

    if (trackId.empty()) {
      result->Error("Bad Arguments", "setVolume() Empty track provided");
      return;
    }

    if (!volume.has_value()) {
      result->Error("Bad Arguments", "setVolume() No volume provided");
      return;
    }

    if (volume.value() < 0) {
      result->Error("Bad Arguments", "setVolume() Volume must be positive");
      return;
    }

    // Fogata: by its owner, and held while it is used, as for
    // mediaStreamTrackSetEnable.
    scoped_refptr<RTCMediaTrack> held =
        MediaTrackForId(trackId, findString(params, "peerConnectionId"));
    RTCMediaTrack* track = held.get();
    if (nullptr == track) {
      result->Error("setVolume", "setVolume() Unable to find provided track");
      return;
    }

    std::string kind = track->kind().std_string();
    if (0 != kind.compare("audio")) {
      result->Error("setVolume",
                    "setVolume() Only audio tracks can have volume set");
      return;
    }

    // Fogata: a received track's in the sender lane, as it waits for libwebrtc's threads,
    // which another connection's close can hold (audit 21-Dec, NA219).
    const std::string owner = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = owner.empty() ? nullptr : PeerConnectionForId(owner);
    if (pc != nullptr) {
      const double level = volume.value();
      OnConnectionLane(
          "setVolume", owner, pc, held,
          [level](RTCPeerConnection*, RTCMediaTrack* lent,
                  std::unique_ptr<MethodResultProxy> answer) {
            static_cast<RTCAudioTrack*>(lent)->SetVolume(level);
            answer->Success();
          },
          std::move(result));
      return;
    }
    static_cast<RTCAudioTrack*>(track)->SetVolume(volume.value());
    result->Success();
  } else if (method_call.method_name().compare("getLocalDescription") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap constraints = findMap(params, "description");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("GetLocalDescription",
                    "GetLocalDescription() peerConnection is null");
      return;
    }

    // Fogata: read in the sender lane, as a renegotiation reads it after each offer or answer and it waits for libwebrtc's signalling thread (OnConnectionLane).
    OnConnectionLane(
        "getLocalDescription", peerConnectionId, pc, nullptr,
        [this](RTCPeerConnection* connection, RTCMediaTrack*,
               std::unique_ptr<MethodResultProxy> answer) {
          GetLocalDescription(connection, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("getRemoteDescription") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap constraints = findMap(params, "description");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("GetRemoteDescription",
                    "GetRemoteDescription() peerConnection is null");
      return;
    }

    // Fogata: read in the sender lane, as getLocalDescription (OnConnectionLane).
    OnConnectionLane(
        "getRemoteDescription", peerConnectionId, pc, nullptr,
        [this](RTCPeerConnection* connection, RTCMediaTrack*,
               std::unique_ptr<MethodResultProxy> answer) {
          GetRemoteDescription(connection, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("mediaStreamAddTrack") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string streamId = findString(params, "streamId");
    const std::string trackId = findString(params, "trackId");

    scoped_refptr<RTCMediaStream> stream = MediaStreamForId(streamId);
    if (stream == nullptr) {
      result->Error("MediaStreamAddTrack",
                    "MediaStreamAddTrack() stream is null");
      return;
    }

    // Fogata: by its owner, so a local track never stands for a received one (a stream
    // made to show a participant's picture holds the track they send). A received one is
    // noted with its stream, which then never lets go of this device's own track of the
    // same id (ReceivedInStreams, fogata_track_owner.h).
    const std::string owner = findString(params, "peerConnectionId");
    scoped_refptr<RTCMediaTrack> track;
    bool received = false;
    if (OwnedByConnection(owner)) {
      track = ReceivedTrackForId(trackId, owner);
      received = track != nullptr;
    }
    if (track == nullptr)
      track = MediaTrackForId(trackId, owner);
    if (track == nullptr) {
      result->Error("MediaStreamAddTrack",
                    "MediaStreamAddTrack() track is null");
      return;
    }

    if (received)
      received_in_streams_.Add(streamId, trackId);
    MediaStreamAddTrack(stream, track, std::move(result));
  } else if (method_call.method_name().compare("mediaStreamRemoveTrack") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string streamId = findString(params, "streamId");
    const std::string trackId = findString(params, "trackId");

    scoped_refptr<RTCMediaStream> stream = MediaStreamForId(streamId);
    if (stream == nullptr) {
      result->Error("MediaStreamRemoveTrack",
                    "MediaStreamRemoveTrack() stream is null");
      return;
    }

    // Fogata: by its owner, as for mediaStreamAddTrack.
    scoped_refptr<RTCMediaTrack> track =
        MediaTrackForId(trackId, findString(params, "peerConnectionId"));
    if (track == nullptr) {
      result->Error("MediaStreamRemoveTrack",
                    "MediaStreamRemoveTrack() track is null");
      return;
    }

    // Fogata: removed by the native track it wraps (the wrapper is a new one), and no
    // longer noted with the stream.
    received_in_streams_.Remove(streamId, trackId);
    MediaStreamRemoveTrack(stream, track, std::move(result));
  } else if (method_call.method_name().compare("addTrack") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const std::string trackId = findString(params, "trackId");
    const EncodableList streamIds = findList(params, "streamIds");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("AddTrack", "AddTrack() peerConnection is null");
      return;
    }

    scoped_refptr<RTCMediaTrack> track = MediaTracksForId(trackId);
    if (track == nullptr) {
      result->Error("AddTrack", "AddTrack() track is null");
      return;
    }
    std::vector<std::string> ids;
    for (EncodableValue value : streamIds) {
      ids.push_back(GetValue<std::string>(value));
    }

    AddTrack(pc, track, ids, std::move(result));

  } else if (method_call.method_name().compare("removeTrack") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const std::string senderId = findString(params, "senderId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("removeTrack", "removeTrack() peerConnection is null");
      return;
    }

    RemoveTrack(pc, senderId, std::move(result));

  } else if (method_call.method_name().compare("addTransceiver") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const EncodableMap transceiverInit = findMap(params, "transceiverInit");
    const std::string mediaType = findString(params, "mediaType");
    const std::string trackId = findString(params, "trackId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("addTransceiver",
                    "addTransceiver() peerConnection is null");
      return;
    }
    // Fogata: in the sender lane (OnConnectionLane), as every call a call makes about
    // a connection: a first offer, a voice connected anew. The track is looked up and
    // the init read here, on the platform thread; the track is held by the lane.
    scoped_refptr<RTCMediaTrack> track = MediaTrackForId(trackId);
    const RTCMediaType type = stringToMediaType(mediaType);
    scoped_refptr<RTCRtpTransceiverInit> init =
        transceiverInit.empty() ? scoped_refptr<RTCRtpTransceiverInit>()
                                : mapToRtpTransceiverInit(transceiverInit);
    OnConnectionLane(
        "addTransceiver", peerConnectionId, pc, track,
        [this, type, init](RTCPeerConnection* connection, RTCMediaTrack* held,
                           std::unique_ptr<MethodResultProxy> answer) {
          AddTransceiver(connection, held, type, init, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("getTransceivers") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getTransceivers",
                    "getTransceivers() peerConnection is null");
      return;
    }

    // Fogata: off the platform thread, in the sender lane (flutter_webrtc_base.h).
    OnConnectionLane(
        "getTransceivers", peerConnectionId, pc, nullptr,
        [this](RTCPeerConnection* connection, RTCMediaTrack*,
               std::unique_ptr<MethodResultProxy> answer) {
          GetTransceivers(connection, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("getReceivers") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getReceivers", "getReceivers() peerConnection is null");
      return;
    }

    // Fogata: listed in the sender lane, as getTransceivers (OnConnectionLane).
    OnConnectionLane(
        "getReceivers", peerConnectionId, pc, nullptr,
        [this](RTCPeerConnection* connection, RTCMediaTrack*,
               std::unique_ptr<MethodResultProxy> answer) {
          GetReceivers(connection, std::move(answer));
        },
        std::move(result));

  } else if (method_call.method_name().compare("getSenders") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getSenders", "getSenders() peerConnection is null");
      return;
    }

    // Fogata: listed in the sender lane, as getTransceivers (OnConnectionLane).
    OnConnectionLane(
        "getSenders", peerConnectionId, pc, nullptr,
        [this](RTCPeerConnection* connection, RTCMediaTrack*,
               std::unique_ptr<MethodResultProxy> answer) {
          GetSenders(connection, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("rtpSenderSetTrack") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("rtpSenderSetTrack",
                    "rtpSenderSetTrack() peerConnection is null");
      return;
    }

    const std::string trackId = findString(params, "trackId");
    scoped_refptr<RTCMediaTrack> track = MediaTrackForId(trackId);

    const std::string rtpSenderId = findString(params, "rtpSenderId");
    if (rtpSenderId.empty()) {
      result->Error("rtpSenderSetTrack",
                    "rtpSenderSetTrack() rtpSenderId is null or empty");
      return;
    }
    // Fogata: off the platform thread, in the sender lane (flutter_webrtc_base.h).
    OnConnectionLane(
        "rtpSenderSetTrack", peerConnectionId, pc, track,
        [this, rtpSenderId](RTCPeerConnection* connection, RTCMediaTrack* held,
                            std::unique_ptr<MethodResultProxy> answer) {
          RtpSenderSetTrack(connection, held, rtpSenderId, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare(
                 "rtpReceiverFlushJitterBuffer") == 0) {
    // Fogata: drops what the jitter buffer holds of an audio receiver's stream
    // (voice held up by the network), without a renegotiation.
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("rtpReceiverFlushJitterBuffer",
                    "rtpReceiverFlushJitterBuffer() peerConnection is null");
      return;
    }
    const std::string rtpReceiverId = findString(params, "rtpReceiverId");
    // Fogata: in the sender lane, as setVolume.
    OnConnectionLane(
        "rtpReceiverFlushJitterBuffer", peerConnectionId, pc, nullptr,
        [this, rtpReceiverId](RTCPeerConnection* connection, RTCMediaTrack*,
                              std::unique_ptr<MethodResultProxy> answer) {
          auto receiver = GetRtpReceiverById(connection, rtpReceiverId);
          if (receiver == nullptr) {
            answer->Error("rtpReceiverFlushJitterBuffer",
                          "rtpReceiverFlushJitterBuffer() receiver is null");
            return;
          }
          receiver->FlushJitterBuffer();
          answer->Success();
        },
        std::move(result));
  } else if (method_call.method_name().compare("rtpSenderSetStreams") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("rtpSenderSetStream",
                    "rtpSenderSetStream() peerConnection is null");
      return;
    }

    const EncodableList encodableStreamIds = findList(params, "streamIds");
    if (encodableStreamIds.empty()) {
      result->Error("rtpSenderSetStream",
                    "rtpSenderSetStream() streamId is null or empty");
      return;
    }
    std::vector<std::string> streamIds{};
    for (EncodableValue value : encodableStreamIds) {
      streamIds.push_back(GetValue<std::string>(value));
    }

    const std::string rtpSenderId = findString(params, "rtpSenderId");
    if (rtpSenderId.empty()) {
      result->Error("rtpSenderSetStream",
                    "rtpSenderSetStream() rtpSenderId is null or empty");
      return;
    }
    RtpSenderSetStream(pc, streamIds, rtpSenderId, std::move(result));
  } else if (method_call.method_name().compare("rtpSenderReplaceTrack") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("rtpSenderReplaceTrack",
                    "rtpSenderReplaceTrack() peerConnection is null");
      return;
    }

    const std::string trackId = findString(params, "trackId");
    scoped_refptr<RTCMediaTrack> track = MediaTrackForId(trackId);

    const std::string rtpSenderId = findString(params, "rtpSenderId");
    if (rtpSenderId.empty()) {
      result->Error("rtpSenderReplaceTrack",
                    "rtpSenderReplaceTrack() rtpSenderId is null or empty");
      return;
    }
    // Fogata: off the platform thread, in the sender lane (flutter_webrtc_base.h): a
    // mute's change of the senders never freezes the window while another connection's
    // close holds libwebrtc's signalling thread. The voice stops at once all the same:
    // the application set the microphone's silence first (fogata_mic_silence.h).
    OnConnectionLane(
        "rtpSenderReplaceTrack", peerConnectionId, pc, track,
        [this, rtpSenderId](RTCPeerConnection* connection, RTCMediaTrack* held,
                            std::unique_ptr<MethodResultProxy> answer) {
          RtpSenderReplaceTrack(connection, held, rtpSenderId, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("rtpSenderSetParameters") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("rtpSenderSetParameters",
                    "rtpSenderSetParameters() peerConnection is null");
      return;
    }

    const std::string rtpSenderId = findString(params, "rtpSenderId");
    if (rtpSenderId.empty()) {
      result->Error("rtpSenderSetParameters",
                    "rtpSenderSetParameters() rtpSenderId is null or empty");
      return;
    }

    const EncodableMap parameters = findMap(params, "parameters");
    if (0 == parameters.size()) {
      result->Error("rtpSenderSetParameters",
                    "rtpSenderSetParameters() parameters is null or empty");
      return;
    }

    // Fogata: in the sender lane, as createOffer.
    OnConnectionLane(
        "rtpSenderSetParameters", peerConnectionId, pc, nullptr,
        [this, rtpSenderId, parameters](RTCPeerConnection* connection, RTCMediaTrack*,
                                        std::unique_ptr<MethodResultProxy> answer) {
          RtpSenderSetParameters(connection, rtpSenderId, parameters,
                                 std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("rtpTransceiverStop") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("rtpTransceiverStop",
                    "rtpTransceiverStop() peerConnection is null");
      return;
    }

    const std::string transceiverId = findString(params, "transceiverId");
    if (transceiverId.empty()) {
      result->Error("rtpTransceiverStop",
                    "rtpTransceiverStop() transceiverId is null or empty");
      return;
    }

    RtpTransceiverStop(pc, transceiverId, std::move(result));
  } else if (method_call.method_name().compare(
                 "rtpTransceiverGetCurrentDirection") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error(
          "rtpTransceiverGetCurrentDirection",
          "rtpTransceiverGetCurrentDirection() peerConnection is null");
      return;
    }

    const std::string transceiverId = findString(params, "transceiverId");
    if (transceiverId.empty()) {
      result->Error("rtpTransceiverGetCurrentDirection",
                    "rtpTransceiverGetCurrentDirection() transceiverId is "
                    "null or empty");
      return;
    }

    // Fogata: read in the sender lane (OnConnectionLane): a mute reads the voice
    // channel's current direction, and it waits for libwebrtc's signalling thread.
    OnConnectionLane(
        "rtpTransceiverGetCurrentDirection", peerConnectionId, pc, nullptr,
        [this, transceiverId](RTCPeerConnection* connection, RTCMediaTrack*,
                              std::unique_ptr<MethodResultProxy> answer) {
          RtpTransceiverGetCurrentDirection(connection, transceiverId, std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("rtpTransceiverSetDirection") ==
             0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("rtpTransceiverSetDirection",
                    "rtpTransceiverSetDirection() peerConnection is null");
      return;
    }

    const std::string transceiverId = findString(params, "transceiverId");
    if (transceiverId.empty()) {
      result->Error("rtpTransceiverSetDirection",
                    "rtpTransceiverSetDirection() transceiverId is "
                    "null or empty");
      return;
    }

    const std::string direction = findString(params, "direction");
    if (transceiverId.empty()) {
      result->Error("rtpTransceiverSetDirection",
                    "rtpTransceiverSetDirection() direction is null or empty");
      return;
    }

    // Fogata: in the sender lane, as createOffer.
    OnConnectionLane(
        "rtpTransceiverSetDirection", peerConnectionId, pc, nullptr,
        [this, transceiverId, direction](RTCPeerConnection* connection, RTCMediaTrack*,
                                         std::unique_ptr<MethodResultProxy> answer) {
          RtpTransceiverSetDirection(connection, transceiverId, direction,
                                     std::move(answer));
        },
        std::move(result));
  } else if (method_call.method_name().compare("setConfiguration") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("setConfiguration",
                    "setConfiguration() peerConnection is null");
      return;
    }

    const EncodableMap configuration = findMap(params, "configuration");
    if (configuration.empty()) {
      result->Error("setConfiguration",
                    "setConfiguration() configuration is null or empty");
      return;
    }
    SetConfiguration(pc, configuration, std::move(result));
  } else if (method_call.method_name().compare("captureFrame") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string path = findString(params, "path");
    if (path.empty()) {
      result->Error("captureFrame", "captureFrame() path is null or empty");
      return;
    }

    const std::string trackId = findString(params, "trackId");
    // Fogata: by its owner, as for mediaStreamTrackSetEnable.
    scoped_refptr<RTCMediaTrack> held =
        MediaTrackForId(trackId, findString(params, "peerConnectionId"));
    RTCMediaTrack* track = held.get();
    if (nullptr == track) {
      result->Error("captureFrame", "captureFrame() track is null");
      return;
    }
    std::string kind = track->kind().std_string();
    if (0 != kind.compare("video")) {
      result->Error("captureFrame", "captureFrame() track not is video track");
      return;
    }
    CaptureFrame(reinterpret_cast<RTCVideoTrack*>(track), path,
                 std::move(result));

  } else if (method_call.method_name().compare("createLocalMediaStream") == 0) {
    CreateLocalMediaStream(std::move(result));
  } else if (method_call.method_name().compare("canInsertDtmf") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const std::string rtpSenderId = findString(params, "rtpSenderId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("canInsertDtmf", "canInsertDtmf() peerConnection is null");
      return;
    }

    auto rtpSender = GetRtpSenderById(pc, rtpSenderId);

    if (rtpSender == nullptr) {
      result->Error("sendDtmf", "sendDtmf() rtpSender is null");
      return;
    }
    auto dtmfSender = rtpSender->dtmf_sender();
    bool canInsertDtmf = dtmfSender->CanInsertDtmf();

    result->Success(EncodableValue(canInsertDtmf));
  } else if (method_call.method_name().compare("sendDtmf") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    const std::string rtpSenderId = findString(params, "rtpSenderId");
    const std::string tone = findString(params, "tone");
    int duration = findInt(params, "duration");
    int gap = findInt(params, "gap");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("sendDtmf", "sendDtmf() peerConnection is null");
      return;
    }

    auto rtpSender = GetRtpSenderById(pc, rtpSenderId);

    if (rtpSender == nullptr) {
      result->Error("sendDtmf", "sendDtmf() rtpSender is null");
      return;
    }

    auto dtmfSender = rtpSender->dtmf_sender();
    dtmfSender->InsertDtmf(tone, duration, gap);

    result->Success();
  } else if (method_call.method_name().compare("getRtpSenderCapabilities") ==
             0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    RTCMediaType mediaType = RTCMediaType::AUDIO;
    const std::string kind = findString(params, "kind");
    if (0 == kind.compare("video")) {
      mediaType = RTCMediaType::VIDEO;
    } else if (0 == kind.compare("audio")) {
      mediaType = RTCMediaType::AUDIO;
    } else {
      result->Error("getRtpSenderCapabilities",
                    "getRtpSenderCapabilities() kind is null or empty");
      return;
    }
    auto capabilities = factory_->GetRtpSenderCapabilities(mediaType);
    EncodableMap map;
    EncodableList codecsList;
    for (auto codec : capabilities->codecs().std_vector()) {
      EncodableMap codecMap;
      codecMap[EncodableValue("mimeType")] =
          EncodableValue(codec->mime_type().std_string());
      codecMap[EncodableValue("clockRate")] =
          EncodableValue(codec->clock_rate());
      codecMap[EncodableValue("channels")] = EncodableValue(codec->channels());
      codecMap[EncodableValue("sdpFmtpLine")] =
          EncodableValue(codec->sdp_fmtp_line().std_string());
      codecsList.push_back(EncodableValue(codecMap));
    }
    map[EncodableValue("codecs")] = EncodableValue(codecsList);
    map[EncodableValue("headerExtensions")] = EncodableValue(EncodableList());
    map[EncodableValue("fecMechanisms")] = EncodableValue(EncodableList());

    result->Success(EncodableValue(map));
  } else if (method_call.method_name().compare("getRtpReceiverCapabilities") ==
             0) {
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    RTCMediaType mediaType = RTCMediaType::AUDIO;
    const std::string kind = findString(params, "kind");
    if (0 == kind.compare("video")) {
      mediaType = RTCMediaType::VIDEO;
    } else if (0 == kind.compare("audio")) {
      mediaType = RTCMediaType::AUDIO;
    } else {
      result->Error("getRtpSenderCapabilities",
                    "getRtpSenderCapabilities() kind is null or empty");
      return;
    }
    auto capabilities = factory_->GetRtpReceiverCapabilities(mediaType);
    EncodableMap map;
    EncodableList codecsList;
    for (auto codec : capabilities->codecs().std_vector()) {
      EncodableMap codecMap;
      codecMap[EncodableValue("mimeType")] =
          EncodableValue(codec->mime_type().std_string());
      codecMap[EncodableValue("clockRate")] =
          EncodableValue(codec->clock_rate());
      codecMap[EncodableValue("channels")] = EncodableValue(codec->channels());
      codecMap[EncodableValue("sdpFmtpLine")] =
          EncodableValue(codec->sdp_fmtp_line().std_string());
      codecsList.push_back(EncodableValue(codecMap));
    }
    map[EncodableValue("codecs")] = EncodableValue(codecsList);
    map[EncodableValue("headerExtensions")] = EncodableValue(EncodableList());
    map[EncodableValue("fecMechanisms")] = EncodableValue(EncodableList());

    result->Success(EncodableValue(map));
  } else if (method_call.method_name().compare("setCodecPreferences") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    const std::string peerConnectionId = findString(params, "peerConnectionId");
    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("setCodecPreferences",
                    "setCodecPreferences() peerConnection is null");
      return;
    }

    const std::string transceiverId = findString(params, "transceiverId");
    if (transceiverId.empty()) {
      result->Error("setCodecPreferences",
                    "setCodecPreferences() transceiverId is null or empty");
      return;
    }

    const EncodableList codecs = findList(params, "codecs");
    if (codecs.empty()) {
      result->Error("Bad Arguments", "Codecs is required");
      return;
    }
    RtpTransceiverSetCodecPreferences(pc, transceiverId, codecs,
                                      std::move(result));
  } else if (method_call.method_name().compare("getSignalingState") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getSignalingState",
                    "getSignalingState() peerConnection is null");
      return;
    }
    EncodableMap state;
    state[EncodableValue("state")] =
        signalingStateString(pc->signaling_state());
    result->Success(EncodableValue(state));
  } else if (method_call.method_name().compare("getIceGatheringState") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getIceGatheringState",
                    "getIceGatheringState() peerConnection is null");
      return;
    }
    EncodableMap state;
    state[EncodableValue("state")] =
        iceGatheringStateString(pc->ice_gathering_state());
    result->Success(EncodableValue(state));
  } else if (method_call.method_name().compare("getIceConnectionState") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getIceConnectionState",
                    "getIceConnectionState() peerConnection is null");
      return;
    }
    EncodableMap state;
    state[EncodableValue("state")] =
        iceConnectionStateString(pc->ice_connection_state());
    result->Success(EncodableValue(state));
  } else if (method_call.method_name().compare("getConnectionState") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Null constraints arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());

    const std::string peerConnectionId = findString(params, "peerConnectionId");

    RTCPeerConnection* pc = PeerConnectionForId(peerConnectionId);
    if (pc == nullptr) {
      result->Error("getConnectionState",
                    "getConnectionState() peerConnection is null");
      return;
    }
    EncodableMap state;
    state[EncodableValue("state")] =
        peerConnectionStateString(pc->peer_connection_state());
    result->Success(EncodableValue(state));
  } else if (method_call.method_name().compare("setLogSeverity") == 0) {
    if (!method_call.arguments()) {
      result->Error("Bad Arguments", "Bad arguments received");
      return;
    }
    const EncodableMap params =
        GetValue<EncodableMap>(*method_call.arguments());
    std::string severityStr = findString(params, "severity");
    if (severityStr.empty() == false) {
      RTCLoggingSeverity severity = str2LogSeverity(severityStr);
      initLoggerCallback(severity);
    }
    result->Success();
  } else {
    result->NotImplemented();
  }
}

void FlutterWebRTC::initLoggerCallback(RTCLoggingSeverity severity) {
  if (eventChannelProxy == nullptr) {
    eventChannelProxy = event_channel();
  }

  libwebrtc::LibWebRTCLogging::setLogSink(severity, [](const string& message) {
    EncodableMap info;
    info[EncodableValue("event")] = "onLogData";
    info[EncodableValue("data")] = message.c_string();
    eventChannelProxy->Success(EncodableValue(info), false);
  });
}

RTCLoggingSeverity FlutterWebRTC::str2LogSeverity(std::string str) {
  if (str == "verbose")
    return Verbose;
  else if (str == "info")
    return Info;
  else if (str == "warning")
    return Warning;
  else if (str == "error")
    return Error;
  else if (str == "none")
    return None;

  return None;
}

}  // namespace flutter_webrtc_plugin
