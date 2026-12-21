#include "flutter_screen_capture.h"
#include "flutter_utf8_sanitize.h"
#include "task_runner.h"

#ifdef __linux__
#include "portal_screen_capturer.h"
#endif

#ifdef _WIN32
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>

#include <cstdint>
#include <cstdlib>
#endif

#include <chrono>
#include <iostream>
#include <stdexcept>
#include <thread>
#include <utility>

namespace flutter_webrtc_plugin {

// Fogata: whether a window source is one of this process's own windows, which are not
// offered: shared, the call's tiles would show the share inside itself, again and again.
// On Windows a window's source id is its HWND, in decimal; elsewhere nothing is left out
// here (macOS leaves them out in its own list).
static bool OwnWindow(const scoped_refptr<MediaSource>& source) {
#ifdef _WIN32
  if (source->type() != kWindow) return false;
  const std::string id = source->id().std_string();
  char* end = nullptr;
  const long long value = std::strtoll(id.c_str(), &end, 10);
  if (id.empty() || end == nullptr || *end != '\0') return false;
  DWORD pid = 0;
  GetWindowThreadProcessId(
      reinterpret_cast<HWND>(static_cast<intptr_t>(value)), &pid);
  return pid != 0 && pid == GetCurrentProcessId();
#else
  (void)source;
  return false;
#endif
}

namespace {

// Fogata: stops a screen's sound without waiting on the platform thread: its feeding
// stops at once (Quiet: nothing of libwebrtc is touched after), and the rest is let go
// of elsewhere (Close). Windows: on a thread of its own, as stopping and releasing the
// WASAPI client may wait on a stalled audio service. Elsewhere on the capture worker
// [worker] (FlutterWebRTCBase::capture_worker_): the PipeWire stream's end waits for
// PipeWire's thread.
void StopElsewhere(std::unique_ptr<LoopbackCapturer> capturer, AudioWorker& worker) {
  if (!capturer) return;
  capturer->Quiet();
  std::shared_ptr<LoopbackCapturer> rest(std::move(capturer));
#ifdef _WIN32
  (void)worker;
  std::thread([rest]() { rest->Close(); }).detach();
#else
  // Moved into the job, so that the last hold goes there too.
  worker.Post("captureStop", [rest = std::move(rest)]() { rest->Close(); });
#endif
}

#ifdef _WIN32
// Fogata: how long a share's answer waits for its sound to start: the activation's own
// limit (5 s, application_loopback_capturer.cc) and 2 s for the client's set-up, the 7 s
// the platform thread itself waited before. It takes tens of milliseconds when the audio
// service is well; a start that takes longer goes on without its sound, as one that
// fails, and whatever opens after is let go of.
constexpr std::chrono::milliseconds kSoundStartLimit(7000);

#ifndef NDEBUG
// For tests (debug builds): FOGATA_TEST_SOUND_STALL=<milliseconds> holds each start of
// a screen's sound that long before it opens, as a slow or stalled audio service does.
int TestSoundStall() {
  char* value = nullptr;
  size_t length = 0;
  if (_dupenv_s(&value, &length, "FOGATA_TEST_SOUND_STALL") != 0 ||
      value == nullptr) {
    return 0;
  }
  const int ms = std::atoi(value);
  free(value);
  return ms;
}
#endif

// The opening of a loopback capture, as SoundStart runs it.
class LoopbackOpening : public SoundOpening {
 public:
  explicit LoopbackOpening(std::unique_ptr<LoopbackCapturer> capturer)
      : capturer_(std::move(capturer)) {}

  bool Open() override {
#ifndef NDEBUG
    const int stall = TestSoundStall();
    if (stall > 0) std::this_thread::sleep_for(std::chrono::milliseconds(stall));
#endif
    return capturer_->Open();
  }

  void Close() override {
    if (capturer_) capturer_->Close();
  }

  // Once opened and handed over, on the platform thread.
  std::unique_ptr<LoopbackCapturer> Take() { return std::move(capturer_); }

 private:
  std::unique_ptr<LoopbackCapturer> capturer_;
};
#endif

}  // namespace

#ifdef _WIN32
// Fogata: what getDisplayMedia answers once the share's sound is known: the stream with
// its picture (already captured) and, if the sound starts, its sound.
struct FlutterScreenCapture::PendingSound {
  std::shared_ptr<MethodResultProxy> result;
  // streamId and videoTracks; audioTracks is added with the answer.
  EncodableMap params;
  std::string stream_id;
  std::string video_track_id;
  scoped_refptr<RTCMediaStream> stream;
  scoped_refptr<RTCDesktopCapturer> capturer;
  scoped_refptr<RTCAudioSource> source;
  scoped_refptr<RTCAudioTrack> track;
  std::shared_ptr<SoundStart> start;
};
#endif

FlutterScreenCapture::FlutterScreenCapture(FlutterWebRTCBase* base)
    : base_(base) {
#ifdef _WIN32
  // The plugin's runner (a hidden window's messages) is made before this and goes
  // after it (windows/flutter_webrtc_plugin.cc).
  TaskRunner* runner = base_->task_runner_;
  PlatformQueue::Enqueue enqueue;
  if (runner != nullptr) {
    enqueue = [runner](std::function<void()> task) {
      runner->EnqueueTask(std::move(task));
    };
  }
  sound_queue_ = std::make_shared<PlatformQueue>(std::move(enqueue));
#endif
}

FlutterScreenCapture::~FlutterScreenCapture() {
#ifdef _WIN32
  // Nothing reaches the platform thread from here on. A sound still starting answers
  // nobody (the engine is going) and lets go of itself once it opens; it holds nothing
  // of libwebrtc's nor of this. A running one stops feeding now, before libwebrtc ends
  // (~FlutterWebRTCBase), and is let go of on a thread of its own.
  sound_queue_->Close();
  if (pending_sound_) {
    pending_sound_->start->Cancel();
    pending_sound_.reset();
  }
  StopElsewhere(std::move(loopback_capturer_), base_->capture_worker_);
  loopback_audio_source_ = nullptr;
  loopback_owner_ = nullptr;
#endif
}

bool FlutterScreenCapture::BuildDesktopSourcesList(const EncodableList& types,
                                                   bool force_reload) {
  size_t size = types.size();
  sources_.clear();
#ifdef __linux__
  // Fogata: where GTK draws on Wayland the portal shares the screen; libwebrtc's lists
  // would be XWayland's, whose capture shows only black (desktop_session.h).
  if (PortalScreenCapturer::Available()) return true;
#endif
  for (size_t i = 0; i < size; i++) {
    std::string type_str = GetValue<std::string>(types[i]);
    DesktopType desktop_type = DesktopType::kScreen;
    if (type_str == "screen") {
      desktop_type = DesktopType::kScreen;
    } else if (type_str == "window") {
      desktop_type = DesktopType::kWindow;
    } else {
      return false;
    }
    scoped_refptr<RTCDesktopMediaList> source_list;
    auto it = medialist_.find(desktop_type);
    if (it != medialist_.end()) {
      source_list = (*it).second;
    } else {
      source_list = base_->desktop_device_->GetDesktopMediaList(desktop_type);
      source_list->RegisterMediaListObserver(this);
      medialist_[desktop_type] = source_list;
    }
#ifdef __linux__
    try {
      source_list->UpdateSourceList(force_reload, false);
    } catch (...) {
      continue;
    }
#else
    source_list->UpdateSourceList(force_reload, false);
#endif
    int count = source_list->GetSourceCount();
    for (int j = 0; j < count; j++) {
      sources_.push_back(source_list->GetSource(j));
    }
  }
  return true;
}

void FlutterScreenCapture::GetDesktopSources(
    const EncodableList& types,
    std::unique_ptr<MethodResultProxy> result) {
  if (!BuildDesktopSourcesList(types, true)) {
    result->Error("Bad Arguments", "Failed to get desktop sources");
    return;
  }

  EncodableList sources;
  for (auto source : sources_) {
    if (OwnWindow(source)) continue;
    EncodableMap info;
    info[EncodableValue("id")] = EncodableValue(source->id().std_string());
    info[EncodableValue("name")] =
        EncodableValue(SanitizeUtf8ForFlutter(source->name().std_string()));
    info[EncodableValue("type")] =
        EncodableValue(source->type() == kWindow ? "window" : "screen");
    // TODO "thumbnailSize"
    info[EncodableValue("thumbnailSize")] = EncodableMap{
        {EncodableValue("width"), EncodableValue(0)},
        {EncodableValue("height"), EncodableValue(0)},
    };
    sources.push_back(EncodableValue(info));
  }

  auto map = EncodableMap();
  map[EncodableValue("sources")] = sources;
  result->Success(EncodableValue(map));
}

void FlutterScreenCapture::UpdateDesktopSources(
    const EncodableList& types,
    std::unique_ptr<MethodResultProxy> result) {
  if (!BuildDesktopSourcesList(types, false)) {
    result->Error("Bad Arguments", "Failed to update desktop sources");
    return;
  }
  auto map = EncodableMap();
  map[EncodableValue("result")] = true;
  result->Success(EncodableValue(map));
}

void FlutterScreenCapture::OnMediaSourceAdded(
    scoped_refptr<MediaSource> source) {
  EncodableMap info;
  info[EncodableValue("event")] = "desktopSourceAdded";
  info[EncodableValue("id")] = EncodableValue(source->id().std_string());
  info[EncodableValue("name")] =
      EncodableValue(SanitizeUtf8ForFlutter(source->name().std_string()));
  info[EncodableValue("type")] =
      EncodableValue(source->type() == kWindow ? "window" : "screen");
  // TODO "thumbnailSize"
  info[EncodableValue("thumbnailSize")] = EncodableMap{
      {EncodableValue("width"), EncodableValue(0)},
      {EncodableValue("height"), EncodableValue(0)},
  };
  base_->event_channel()->Success(EncodableValue(info));
}

void FlutterScreenCapture::OnMediaSourceRemoved(
    scoped_refptr<MediaSource> source) {
  EncodableMap info;
  info[EncodableValue("event")] = "desktopSourceRemoved";
  info[EncodableValue("id")] = EncodableValue(source->id().std_string());
  base_->event_channel()->Success(EncodableValue(info));
}

void FlutterScreenCapture::OnMediaSourceNameChanged(
    scoped_refptr<MediaSource> source) {
  EncodableMap info;
  info[EncodableValue("event")] = "desktopSourceNameChanged";
  info[EncodableValue("id")] = EncodableValue(source->id().std_string());
  info[EncodableValue("name")] =
      EncodableValue(SanitizeUtf8ForFlutter(source->name().std_string()));
  base_->event_channel()->Success(EncodableValue(info));
}

void FlutterScreenCapture::OnMediaSourceThumbnailChanged(
    scoped_refptr<MediaSource> source) {
  EncodableMap info;
  info[EncodableValue("event")] = "desktopSourceThumbnailChanged";
  info[EncodableValue("id")] = EncodableValue(source->id().std_string());
  info[EncodableValue("thumbnail")] =
      EncodableValue(source->thumbnail().std_vector());
  base_->event_channel()->Success(EncodableValue(info));
}

void FlutterScreenCapture::OnStart(scoped_refptr<RTCDesktopCapturer> capturer) {
}

void FlutterScreenCapture::OnPaused(
    scoped_refptr<RTCDesktopCapturer> capturer) {}

// The capturer is held by the task, so another one made meanwhile cannot take its
// address and be taken for it. That hold can be the last one (a capturer stopped as its
// track was let go of): it is given back on the capture worker (LetGoOf), as the
// capturer's end waits for its own thread.
void FlutterScreenCapture::OnStop(scoped_refptr<RTCDesktopCapturer> capturer) {
  OnPlatformThread([this, capturer]() mutable {
    Stopped(capturer.get());
    LetGoOf(std::move(capturer));
  });
}

void FlutterScreenCapture::Stopped(RTCDesktopCapturer* capturer) {
#ifdef _WIN32
  if (FailPendingSound(capturer)) return;
#endif
  StopSoundOf(capturer);
  capture_tracks_.erase(capturer);
}

void FlutterScreenCapture::LetGoOf(scoped_refptr<RTCDesktopCapturer> capturer) {
  base_->capture_worker_.Post(std::string(),
                              [gone = std::move(capturer)]() { (void)gone; });
}

void FlutterScreenCapture::OnError(scoped_refptr<RTCDesktopCapturer> capturer) {
  OnPlatformThread([this, capturer]() mutable {
    Failed(capturer.get());
    LetGoOf(std::move(capturer));
  });
}

void FlutterScreenCapture::Failed(RTCDesktopCapturer* capturer) {
#ifdef _WIN32
  // A share not yet answered is answered with the error instead: Dart has no track
  // to be told about.
  if (FailPendingSound(capturer)) return;
#endif
  // Fogata: no sound goes on without its picture, and Dart is told the capture
  // ended (as the portal's and macOS's are), so the share stops instead of
  // showing a frozen picture.
  StopSoundOf(capturer);
  auto it = capture_tracks_.find(capturer);
  if (it == capture_tracks_.end()) return;
  const std::string track_id = it->second;
  capture_tracks_.erase(it);
  EncodableMap event;
  event[EncodableValue("event")] = EncodableValue("mediaStreamTrackEnded");
  event[EncodableValue("trackId")] = EncodableValue(track_id);
  base_->event_channel()->Success(EncodableValue(event));
}

void FlutterScreenCapture::OnPlatformThread(std::function<void()> task) {
  if (base_->task_runner_ != nullptr) {
    base_->task_runner_->EnqueueTask(std::move(task));
  } else {
    task();
  }
}

// Fogata: the sound goes with the capture it was started for. A screen captured again
// (another frame rate) starts the new capture, with its own sound, before the old one
// stops: the old one's end must leave the new sound alone.
void FlutterScreenCapture::StopSoundOf(RTCDesktopCapturer* capturer) {
  if (loopback_capturer_ && capturer == loopback_owner_) {
    StopElsewhere(std::move(loopback_capturer_), base_->capture_worker_);
    loopback_audio_source_ = nullptr;
    loopback_owner_ = nullptr;
  }
}

void FlutterScreenCapture::ForgetDesktopSources() {
  sources_.clear();
  if (medialist_.empty()) return;
  // A list's end waits for its own thread: on the capture worker, as a capturer's.
  auto lists = std::make_shared<std::map<DesktopType, scoped_refptr<RTCDesktopMediaList>>>(
      std::move(medialist_));
  medialist_.clear();
  base_->capture_worker_.Post(std::string(), [lists]() { lists->clear(); });
}

void FlutterScreenCapture::GetDesktopSourceThumbnail(
    std::string source_id,
    int width,
    int height,
    std::unique_ptr<MethodResultProxy> result) {
  (void)width;
  (void)height;
  scoped_refptr<MediaSource> source;
  for (auto src : sources_) {
    if (src->id().std_string() == source_id) {
      source = src;
    }
  }
  if (source.get() == nullptr) {
    result->Error("Bad Arguments", "Failed to get desktop source thumbnail");
    return;
  }
  source->UpdateThumbnail();
  result->Success(EncodableValue(source->thumbnail().std_vector()));
}

namespace {

// Fogata: the sound processing an "audio" map names (echoCancellation,
// autoGainControl, noiseSuppression), off for whatever it leaves out. The
// screen's sound never goes through the audio processing module, but WebRTC
// sets that one module, shared with the microphone, from the source of every
// channel of sound that starts sending: a screen's sound made with everything
// off turned the microphone's echo cancelling and gain control off for as
// long as it went out. The application names the microphone's own settings.
RTCAudioOptions ScreenSoundOptions(const EncodableMap& constraints) {
  const EncodableMap audio = findMap(constraints, "audio");
  RTCAudioOptions options;
  options.echo_cancellation = findBoolean(audio, "echoCancellation");
  options.auto_gain_control = findBoolean(audio, "autoGainControl");
  options.noise_suppression = findBoolean(audio, "noiseSuppression");
  options.highpass_filter = false;
  return options;
}

}  // namespace

void FlutterScreenCapture::GetDisplayMedia(
    const EncodableMap& constraints,
    std::unique_ptr<MethodResultProxy> result) {
  std::string source_id = "0";
  // DesktopType source_type = kScreen;
  double fps = 30.0;
  // Whether the OS cursor is composited into the captured frames, driven by the
  // getDisplayMedia "cursor" video constraint. Defaults to true so behaviour is
  // unchanged when the constraint is absent — that is libwebrtc's own default.
  bool show_cursor = true;

  const EncodableMap video = findMap(constraints, "video");
  if (video != EncodableMap()) {
    const EncodableMap deviceId = findMap(video, "deviceId");
    if (deviceId != EncodableMap()) {
      source_id = findString(deviceId, "exact");
      if (source_id.empty()) {
        result->Error("Bad Arguments", "Incorrect video->deviceId->exact");
        return;
      }
      if (source_id != "0") {
        // source_type = DesktopType::kWindow;
      }
    }
    const EncodableMap mandatory = findMap(video, "mandatory");
    if (mandatory != EncodableMap()) {
      double frameRate = findDouble(mandatory, "frameRate");
      if (frameRate != 0.0) {
        fps = frameRate;
      }
    }
    // Accept both the spec's string form ("always"/"never") and a plain bool.
    // Only an explicitly supplied constraint moves off the default, so callers
    // that pass no "cursor" key keep exactly the behaviour they have today.
    const std::string cursor = findString(video, "cursor");
    if (!cursor.empty()) {
      show_cursor = (cursor == "always");
    } else if (video.find(EncodableValue("cursor")) != video.end()) {
      show_cursor = findBoolean(video, "cursor");
    }
  }

#ifdef __linux__
  // Fogata: libwebrtc's own capture under Wayland opens a second, hidden
  // session, offers no windows and may deliver no frames at all.
  if (source_id == "0" && PortalScreenCapturer::Available()) {
    bool capture_audio = false;
    auto audio_it = constraints.find(EncodableValue("audio"));
    if (audio_it != constraints.end()) {
      capture_audio = TypeIs<bool>(audio_it->second)
                          ? GetValue<bool>(audio_it->second)
                          : TypeIs<EncodableMap>(audio_it->second);
    }
    GetDisplayMediaFromPortal(fps, show_cursor, capture_audio,
                              ScreenSoundOptions(constraints), std::move(result));
    return;
  }
#endif

  // Fogata: the source and its capturer first; nothing is captured, sound included,
  // for a source that cannot be.
  EncodableMap video_constraints;
  auto it = constraints.find(EncodableValue("video"));
  if (it != constraints.end() && TypeIs<EncodableMap>(it->second)) {
    video_constraints = GetValue<EncodableMap>(it->second);
  }

  scoped_refptr<MediaSource> source;
  for (auto src : sources_) {
    if (src->id().std_string() == source_id) {
      source = src;
    }
  }

#ifdef __linux__
  // If the caller didn't specify a source (source_id == "0"), fall back to
  // the first available screen. When a specific source_id was requested but
  // isn't in the (possibly stale) cached list, rebuild the list and retry
  // the match instead of silently capturing the wrong source.
  if (!source.get() && !sources_.empty() && source_id == "0") {
    source = sources_.front();
  }
  if (!source.get()) {
    EncodableList types;
    types.push_back(EncodableValue(std::string("screen")));
    BuildDesktopSourcesList(types, true);
    for (auto src : sources_) {
      if (src->id().std_string() == source_id) {
        source = src;
      }
    }
    if (!source.get() && !sources_.empty() && source_id == "0") {
      source = sources_.front();
    }
  }
#endif

  if (!source.get()) {
    result->Error("Bad Arguments", "source not found!");
    return;
  }

  scoped_refptr<RTCDesktopCapturer> desktop_capturer =
      base_->desktop_device_->CreateDesktopCapturer(source, show_cursor);

  if (!desktop_capturer.get()) {
    result->Error("Bad Arguments", "CreateDesktopCapturer failed!");
    return;
  }

  std::string uuid = base_->GenerateUUID();

  scoped_refptr<RTCMediaStream> stream =
      base_->factory_->CreateStream(uuid.c_str());

  EncodableMap params;
  params[EncodableValue("streamId")] = EncodableValue(uuid);

  // VIDEO

  desktop_capturer->RegisterDesktopCapturerObserver(this);

  const char* video_source_label = "screen_capture_input";

  scoped_refptr<RTCVideoSource> video_source =
      base_->factory_->CreateDesktopSource(
          desktop_capturer, video_source_label,
          base_->ParseMediaConstraints(video_constraints));
  // Fogata: every connection that sends this screen at one size shares one encoder
  // of it (FOGATA.md, "One encode of a shared screen"). One track per source.
  video_source->EnableSharedEncode();

  // TODO: RTCVideoSource -> RTCVideoTrack

  scoped_refptr<RTCVideoTrack> track =
      base_->factory_->CreateVideoTrack(video_source, uuid.c_str());

  EncodableList videoTracks;
  EncodableMap info;
  info[EncodableValue("id")] = EncodableValue(track->id().std_string());
  info[EncodableValue("label")] = EncodableValue(track->id().std_string());
  info[EncodableValue("kind")] = EncodableValue(track->kind().std_string());
  info[EncodableValue("enabled")] = EncodableValue(track->enabled());
  videoTracks.push_back(EncodableValue(info));
  params[EncodableValue("videoTracks")] = EncodableValue(videoTracks);

  stream->AddTrack(track);

  base_->local_tracks_[track->id().std_string()] = track;

  base_->local_streams_[uuid] = stream;

  // Fogata: a capturer that cannot start (WebRTC made no capturer for the source, or it
  // could not be selected, a window that has closed) gives no stream, rather than one that
  // never has a picture; and the sound of a share already going on, captured again at
  // another rate, is left as it is: the new sound starts only once its picture has.
  if (desktop_capturer->Start(uint32_t(fps)) == RTCDesktopCapturer::CS_FAILED) {
    desktop_capturer->DeRegisterDesktopCapturerObserver();
    base_->local_tracks_.erase(track->id().std_string());
    base_->local_streams_.erase(uuid);
    result->Error("Bad Arguments", "the screen or window could not be captured");
    return;
  }
  capture_tracks_[desktop_capturer.get()] = track->id().std_string();
  // Fogata: the capture stops when its track or stream is disposed, on the capture
  // worker (Stop tells the observer on libwebrtc's signalling thread and waits for it);
  // until then it ended only with the track's last hold, wherever that went.
  base_->track_closers_[track->id().std_string()] = [desktop_capturer]() {
    desktop_capturer->Stop();
  };

  // AUDIO

  bool capture_audio = false;
  {
    auto audio_it = constraints.find(EncodableValue("audio"));
    if (audio_it != constraints.end()) {
      if (TypeIs<bool>(audio_it->second)) {
        capture_audio = GetValue<bool>(audio_it->second);
      } else if (TypeIs<EncodableMap>(audio_it->second)) {
        capture_audio = true;
      }
    }
  }

  if (capture_audio) {
    // Stop any previous loopback session before starting a new one.
    if (loopback_capturer_) {
      StopElsewhere(std::move(loopback_capturer_), base_->capture_worker_);
      loopback_owner_ = nullptr;
    }
#ifdef _WIN32
    SupersedePendingSound();
#endif

    RTCAudioOptions loopback_opts = ScreenSoundOptions(constraints);
    const std::string loopback_source_label =
      "screen_loopback_input_" + base_->GenerateUUID();
    loopback_audio_source_ = base_->factory_->CreateAudioSource(
      loopback_source_label.c_str(), RTCAudioSource::SourceType::kCustom,
        loopback_opts);

    std::string audio_uuid = base_->GenerateUUID();
    scoped_refptr<RTCAudioTrack> audio_track =
        base_->factory_->CreateAudioTrack(loopback_audio_source_,
                                          audio_uuid.c_str());

    loopback_capturer_ =
        CreateLoopbackCapturer(source_id, source->type() == kWindow);

#ifdef _WIN32
    // Fogata: the sound starts off the platform thread, and the share is answered once
    // it has, could not, or took too long (BeginSound); the picture goes on meanwhile.
    if (loopback_capturer_) {
      auto pending = std::make_shared<PendingSound>();
      pending->result = std::shared_ptr<MethodResultProxy>(std::move(result));
      pending->params = params;
      pending->stream_id = uuid;
      pending->video_track_id = track->id().std_string();
      pending->stream = stream;
      pending->capturer = desktop_capturer;
      pending->source = loopback_audio_source_;
      pending->track = audio_track;
      loopback_audio_source_ = nullptr;
      BeginSound(std::move(pending), std::move(loopback_capturer_));
      return;
    }
#endif

    if (loopback_capturer_ && loopback_capturer_->Start(loopback_audio_source_)) {
      loopback_owner_ = desktop_capturer.get();
      EncodableMap audio_info;
      audio_info[EncodableValue("id")] =
          EncodableValue(audio_track->id().std_string());
      audio_info[EncodableValue("label")] =
          EncodableValue(audio_track->id().std_string());
      audio_info[EncodableValue("kind")] =
          EncodableValue(audio_track->kind().std_string());
      audio_info[EncodableValue("enabled")] =
          EncodableValue(audio_track->enabled());

      EncodableList audioTracks;
      audioTracks.push_back(EncodableValue(audio_info));
      params[EncodableValue("audioTracks")] = EncodableValue(audioTracks);

      stream->AddTrack(audio_track);
      base_->local_tracks_[audio_track->id().std_string()] = audio_track;
    } else {
      // Loopback init failed or not supported — continue without audio.
      loopback_capturer_.reset();
      loopback_audio_source_ = nullptr;
      params[EncodableValue("audioTracks")] = EncodableValue(EncodableList());
    }
  } else {
    params[EncodableValue("audioTracks")] = EncodableValue(EncodableList());
  }

  result->Success(EncodableValue(params));
}

#ifdef _WIN32
void FlutterScreenCapture::BeginSound(std::shared_ptr<PendingSound> pending,
                                      std::unique_ptr<LoopbackCapturer> loopback) {
  pending_sound_ = pending;
  std::shared_ptr<PlatformQueue> queue = sound_queue_;
  // Weak: the start holds this callback, and the pending share holds the start.
  std::weak_ptr<PendingSound> weak = pending;
  pending->start = SoundStart::Begin(
      std::make_shared<LoopbackOpening>(std::move(loopback)), kSoundStartLimit,
      [queue](std::function<void()> task) { return queue->Post(std::move(task)); },
      [](std::shared_ptr<SoundOpening> opening) {
        // Closing may wait on the audio service: on a thread of its own.
        std::thread([opening]() { opening->Close(); }).detach();
      },
      // Called only on the platform thread, from a task queued while the queue was
      // open, so while this is there: the queue closes as this goes, and the runner
      // runs nothing once the plugin started going.
      [this, weak](SoundOutcome outcome) {
        std::shared_ptr<PendingSound> settled = weak.lock();
        if (settled) SoundSettled(settled, outcome);
      });
}

void FlutterScreenCapture::SoundSettled(
    const std::shared_ptr<PendingSound>& pending,
    SoundOutcome outcome) {
  // A share no longer pending was answered when it stopped being (Cancel came first,
  // and then nothing is told): never twice.
  if (pending_sound_ != pending) return;
  pending_sound_.reset();
  std::shared_ptr<SoundOpening> opening = pending->start->TakeOpened();
  if (opening) {
    std::unique_ptr<LoopbackCapturer> loopback =
        static_cast<LoopbackOpening*>(opening.get())->Take();
    // Opened: Start only starts the threads that read it and feed the source.
    if (loopback && loopback->Start(pending->source)) {
      // None was started meanwhile (one start at a time, and a share with sound stops
      // the one before), but two never go on together.
      StopElsewhere(std::move(loopback_capturer_), base_->capture_worker_);
      loopback_capturer_ = std::move(loopback);
      loopback_audio_source_ = pending->source;
      loopback_owner_ = pending->capturer.get();

      scoped_refptr<RTCAudioTrack> audio_track = pending->track;
      EncodableMap audio_info;
      audio_info[EncodableValue("id")] =
          EncodableValue(audio_track->id().std_string());
      audio_info[EncodableValue("label")] =
          EncodableValue(audio_track->id().std_string());
      audio_info[EncodableValue("kind")] =
          EncodableValue(audio_track->kind().std_string());
      audio_info[EncodableValue("enabled")] =
          EncodableValue(audio_track->enabled());

      EncodableList audioTracks;
      audioTracks.push_back(EncodableValue(audio_info));
      pending->params[EncodableValue("audioTracks")] = EncodableValue(audioTracks);

      pending->stream->AddTrack(audio_track);
      base_->local_tracks_[audio_track->id().std_string()] = audio_track;
      pending->result->Success(EncodableValue(pending->params));
      return;
    }
    StopElsewhere(std::move(loopback), base_->capture_worker_);
  }
  if (outcome == SoundOutcome::kTimedOut) {
    std::cerr << "[LoopbackCapturer] The sound did not start in "
              << kSoundStartLimit.count() / 1000
              << " s: the share goes on without it.\n";
  }
  // Loopback init failed or took too long — continue without audio.
  AnswerWithoutSound(*pending);
}

void FlutterScreenCapture::AnswerWithoutSound(PendingSound& pending) {
  pending.params[EncodableValue("audioTracks")] = EncodableValue(EncodableList());
  pending.result->Success(EncodableValue(pending.params));
}

void FlutterScreenCapture::SupersedePendingSound() {
  std::shared_ptr<PendingSound> pending = std::move(pending_sound_);
  pending_sound_ = nullptr;
  if (pending && pending->start->Cancel()) AnswerWithoutSound(*pending);
}

bool FlutterScreenCapture::FailPendingSound(RTCDesktopCapturer* capturer) {
  if (!pending_sound_ || pending_sound_->capturer.get() != capturer) return false;
  std::shared_ptr<PendingSound> pending = std::move(pending_sound_);
  pending_sound_ = nullptr;
  // Never false here: a share that was told is no longer pending.
  if (!pending->start->Cancel()) return false;
  // As a capture that does not start: no stream nor track is kept.
  capture_tracks_.erase(capturer);
  pending->capturer->DeRegisterDesktopCapturerObserver();
  // The capture stops on the capture worker, as a dispose would stop it (its observer,
  // taken off above, is told nothing), and what its closer holds is let go of there.
  auto closer = base_->track_closers_.find(pending->video_track_id);
  if (closer != base_->track_closers_.end()) {
    base_->capture_worker_.Post(
        "captureStop", [close = std::move(closer->second)]() { close(); });
    base_->track_closers_.erase(closer);
  }
  base_->local_tracks_.erase(pending->video_track_id);
  base_->local_streams_.erase(pending->stream_id);
  pending->result->Error("Bad Arguments",
                         "the screen or window could not be captured");
  return true;
}
#endif

#ifdef __linux__
void FlutterScreenCapture::GetDisplayMediaFromPortal(
    double fps,
    bool show_cursor,
    bool capture_audio,
    RTCAudioOptions sound_options,
    std::unique_ptr<MethodResultProxy> result) {
  auto capturer = std::make_shared<PortalScreenCapturer>();
  std::shared_ptr<MethodResultProxy> pending(std::move(result));
  auto track_id = std::make_shared<std::string>();
  scoped_refptr<RTCVideoSource> source = base_->factory_->CreateCustomVideoSource(
      "screen_capture_input", base_->ParseMediaConstraints(EncodableMap()));
  // Fogata: one encoder for every connection that sends it at one size, as for the
  // desktop source above.
  source->EnableSharedEncode();
  capturer->Start(
      show_cursor, int(fps),
      [source](int width, int height, const uint8_t* y, int stride_y,
               const uint8_t* u, int stride_u, const uint8_t* v, int stride_v) {
        source->OnCapturedFrame(RTCVideoFrame::Create(
            width, height, y, stride_y, u, stride_u, v, stride_v));
      },
      [this, capturer, source, pending, track_id, capture_audio, sound_options](
          bool started, const std::string& error) {
        if (!started) {
          pending->Error("getDisplayMedia", error);
          return;
        }
        std::string uuid = base_->GenerateUUID();
        scoped_refptr<RTCMediaStream> stream =
            base_->factory_->CreateStream(uuid.c_str());
        scoped_refptr<RTCVideoTrack> track =
            base_->factory_->CreateVideoTrack(source, uuid.c_str());
        stream->AddTrack(track);
        *track_id = track->id().std_string();
        base_->local_tracks_[*track_id] = track;
        base_->local_streams_[uuid] = stream;
        // Fogata: the capture's frames stop at once and its portal session is
        // closed, here without waiting; its PipeWire stream, whose end waits for
        // PipeWire's thread, is let go of on the capture worker.
        base_->track_stoppers_[*track_id] = [capturer]() { capturer->Quiet(); };
        base_->track_closers_[*track_id] = [capturer]() { capturer->Close(); };
        base_->track_rates_[*track_id] = [capturer](int fps) {
          capturer->SetFps(fps);
        };
        base_->track_refreshers_[*track_id] = [capturer]() {
          return capturer->Refresh();
        };

        EncodableMap info;
        info[EncodableValue("id")] = EncodableValue(*track_id);
        info[EncodableValue("label")] = EncodableValue(*track_id);
        info[EncodableValue("kind")] = EncodableValue(track->kind().std_string());
        info[EncodableValue("enabled")] = EncodableValue(track->enabled());
        EncodableList video_tracks;
        video_tracks.push_back(EncodableValue(info));
        EncodableMap params;
        params[EncodableValue("streamId")] = EncodableValue(uuid);
        params[EncodableValue("videoTracks")] = EncodableValue(video_tracks);
        // The sound of the other applications, while this screen is shared. Not
        // for a window: on Linux the sound cannot be narrowed to the window's own
        // application, and every other one's would go to the whole room.
        EncodableList audio_tracks;
        if (capture_audio && capturer->SharesScreen()) {
          if (loopback_capturer_) {
            StopElsewhere(std::move(loopback_capturer_), base_->capture_worker_);
            loopback_owner_ = nullptr;
          }
          scoped_refptr<RTCAudioSource> sound = base_->factory_->CreateAudioSource(
              ("screen_loopback_input_" + base_->GenerateUUID()).c_str(),
              RTCAudioSource::SourceType::kCustom, sound_options);
          std::shared_ptr<LoopbackCapturer> loopback(
              CreateLoopbackCapturer("0", false).release());
          if (loopback && loopback->Start(sound)) {
            scoped_refptr<RTCAudioTrack> audio = base_->factory_->CreateAudioTrack(
                sound, base_->GenerateUUID().c_str());
            stream->AddTrack(audio);
            const std::string audio_id = audio->id().std_string();
            base_->local_tracks_[audio_id] = audio;
            // Fogata: stopped as the picture is (track_stoppers_ without waiting,
            // track_closers_ on the capture worker), by either track.
            base_->track_stoppers_[audio_id] = [loopback]() { loopback->Quiet(); };
            base_->track_closers_[audio_id] = [loopback]() { loopback->Close(); };
            auto video_stop = base_->track_stoppers_[*track_id];
            base_->track_stoppers_[*track_id] = [video_stop, loopback]() {
              video_stop();
              loopback->Quiet();
            };
            auto video_close = base_->track_closers_[*track_id];
            base_->track_closers_[*track_id] = [video_close, loopback]() {
              video_close();
              loopback->Close();
            };
            EncodableMap audio_info;
            audio_info[EncodableValue("id")] = EncodableValue(audio_id);
            audio_info[EncodableValue("label")] = EncodableValue(audio_id);
            audio_info[EncodableValue("kind")] =
                EncodableValue(audio->kind().std_string());
            audio_info[EncodableValue("enabled")] = EncodableValue(audio->enabled());
            audio_tracks.push_back(EncodableValue(audio_info));
          }
        }
        params[EncodableValue("audioTracks")] = EncodableValue(audio_tracks);
        pending->Success(EncodableValue(params));
      },
      [this, track_id]() {
        EncodableMap event;
        event[EncodableValue("event")] = EncodableValue("mediaStreamTrackEnded");
        event[EncodableValue("trackId")] = EncodableValue(*track_id);
        base_->event_channel()->Success(EncodableValue(event));
      });
}
#endif

}  // namespace flutter_webrtc_plugin
