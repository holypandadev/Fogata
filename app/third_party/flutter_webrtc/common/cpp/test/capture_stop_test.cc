// A camera's or a shared screen's track and stream let go of without holding the platform
// thread (FlutterMediaStream::MediaStreamTrackDispose, MediaStreamDispose, the plugin's own
// code in common/cpp/src/flutter_media_stream.cc). Stopping a capturer waits for its
// thread, and the last hold of a track ends a desktop capturer the same way: a share
// stopped held the platform thread 2.5 s on a loaded computer, with every call queued
// behind it. Here the capturer's stop, the capture's closer and the track's last hold
// each take kSlow, as they can there:
// - each dispose returns at once, its stopper run on the platform thread, the capture
//   stopped and the track let go of on threads of the plugin's own, every map changed
//   and every answer given on the platform thread;
// - with the release worker held (FOGATA_TEST_STALL=trackDispose,streamDispose, the
//   test gate of fogata_audio_worker.h), the capture still stops at once, its lane
//   apart: a share shown stopped stops capturing whatever the releases wait for; the
//   answer comes once the releases are let through; a stream with no track left is
//   answered at once.
// Built with ThreadSanitizer by run_tests.sh: any data race fails the run. libwebrtc's
// objects are the test's own, and the plugin's base (FlutterWebRTCBase) is reduced to
// what the media stream's dispose uses.

#include <unistd.h>

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#include "flutter_media_stream.h"
#include "output_keeper.h"
#include "task_runner.h"

using namespace flutter_webrtc_plugin;
using std::chrono::milliseconds;
using std::chrono::steady_clock;

namespace {

int failures = 0;

void Check(bool ok, const std::string& what) {
  if (!ok) {
    std::printf("FAIL: %s\n", what.c_str());
    failures++;
  }
}

// How long stopping a capturer, closing a capture or the last hold of a track takes.
constexpr milliseconds kSlow(800);
// How long a dispose may hold the platform thread.
constexpr milliseconds kPrompt(150);

std::thread::id platform;

bool OnPlatform() {
  return std::this_thread::get_id() == platform;
}

// The platform thread's queue, as the Linux task runner keeps it.
class Runner : public TaskRunner {
 public:
  void EnqueueTask(TaskClosure task) override {
    std::lock_guard<std::mutex> guard(lock_);
    tasks_.push_back(std::move(task));
  }
  void RunAll() {
    while (true) {
      TaskClosure task;
      {
        std::lock_guard<std::mutex> guard(lock_);
        if (tasks_.empty()) return;
        task = std::move(tasks_.front());
        tasks_.pop_front();
      }
      task();
    }
  }

 private:
  std::mutex lock_;
  std::deque<TaskClosure> tasks_;
};

// An answer, given on the platform thread.
struct Answer {
  bool given = false;
  bool ok = false;
  bool on_platform = false;
};

class Result : public MethodResultProxy {
 public:
  explicit Result(std::shared_ptr<Answer> answer) : answer_(std::move(answer)) {}
  void Success() override { Give(true); }
  void Success(const EncodableValue&) override { Give(true); }
  void Error(const std::string&, const std::string&, const EncodableValue&) override {
    Give(false);
  }
  void Error(const std::string&, const std::string&) override { Give(false); }
  void NotImplemented() override { Give(false); }

 private:
  void Give(bool ok) {
    answer_->given = true;
    answer_->ok = ok;
    answer_->on_platform = OnPlatform();
  }
  std::shared_ptr<Answer> answer_;
};

// Where and whether each slow part ran.
struct Seen {
  std::atomic<bool> ran{false};
  std::atomic<bool> on_platform{false};
  void Note() {
    on_platform = OnPlatform();
    ran = true;
  }
};

// ----- libwebrtc's objects -----

template <typename Base>
class Track : public Base {
 public:
  Track(std::string id, std::string kind) : id_(std::move(id)), kind_(std::move(kind)) {}
  RTCMediaTrack::RTCTrackState state() const override { return RTCMediaTrack::kLive; }
  const libwebrtc::string kind() const override { return kind_; }
  const libwebrtc::string id() const override { return id_; }
  bool enabled() const override { return true; }
  bool set_enabled(bool) override { return true; }

 private:
  std::string id_;
  std::string kind_;
};

// A capture's video track: its last hold ends the capture, which takes kSlow, as
// libwebrtc's desktop capturer does when its track source goes.
class VideoTrack : public Track<RTCVideoTrack> {
 public:
  VideoTrack(std::string id, Seen* gone) : Track(std::move(id), "video"), gone_(gone) {}
  ~VideoTrack() override {
    std::this_thread::sleep_for(kSlow);
    gone_->Note();
  }
  void AddRenderer(RTCVideoRenderer<scoped_refptr<RTCVideoFrame>>*) override {}
  void RemoveRenderer(RTCVideoRenderer<scoped_refptr<RTCVideoFrame>>*) override {}

 private:
  Seen* gone_;
};

class AudioTrack : public Track<RTCAudioTrack> {
 public:
  explicit AudioTrack(std::string id) : Track(std::move(id), "audio") {}
  void SetVolume(double) override {}
  void AddSink(AudioTrackSink*) override {}
  void RemoveSink(AudioTrackSink*) override {}
};

// Its lists unguarded, as libwebrtc's wrapper keeps them: ThreadSanitizer tells if two
// threads use them at once.
class Stream : public RTCMediaStream {
 public:
  bool AddTrack(scoped_refptr<RTCAudioTrack> track) override {
    audio_.push_back(track);
    return true;
  }
  bool AddTrack(scoped_refptr<RTCVideoTrack> track) override {
    video_.push_back(track);
    return true;
  }
  bool RemoveTrack(scoped_refptr<RTCAudioTrack> track) override {
    return Remove(audio_, track.get());
  }
  bool RemoveTrack(scoped_refptr<RTCVideoTrack> track) override {
    return Remove(video_, track.get());
  }
  libwebrtc::vector<scoped_refptr<RTCAudioTrack>> audio_tracks() override {
    return libwebrtc::vector<scoped_refptr<RTCAudioTrack>>(audio_);
  }
  libwebrtc::vector<scoped_refptr<RTCVideoTrack>> video_tracks() override {
    return libwebrtc::vector<scoped_refptr<RTCVideoTrack>>(video_);
  }
  libwebrtc::vector<scoped_refptr<RTCMediaTrack>> tracks() override {
    return libwebrtc::vector<scoped_refptr<RTCMediaTrack>>();
  }
  scoped_refptr<RTCAudioTrack> FindAudioTrack(const libwebrtc::string) override {
    return nullptr;
  }
  scoped_refptr<RTCVideoTrack> FindVideoTrack(const libwebrtc::string) override {
    return nullptr;
  }
  const libwebrtc::string label() override { return "stream"; }
  const libwebrtc::string id() override { return "stream"; }

 private:
  template <typename T>
  static bool Remove(std::vector<scoped_refptr<T>>& list, T* track) {
    for (auto it = list.begin(); it != list.end(); ++it) {
      if (it->get() == track) {
        list.erase(it);
        return true;
      }
    }
    return false;
  }
  std::vector<scoped_refptr<RTCAudioTrack>> audio_;
  std::vector<scoped_refptr<RTCVideoTrack>> video_;
};

// A camera's capturer, whose stop waits kSlow for its thread.
class Capturer : public RTCVideoCapturer {
 public:
  explicit Capturer(Seen* stopped) : stopped_(stopped) {}
  bool StartCapture() override { return true; }
  bool CaptureStarted() override { return !stopped_->ran; }
  void StopCapture() override {
    std::this_thread::sleep_for(kSlow);
    stopped_->Note();
  }

 private:
  Seen* stopped_;
};

class TestBase : public FlutterWebRTCBase {
 public:
  explicit TestBase(TaskRunner* runner) : FlutterWebRTCBase(nullptr, nullptr, runner) {}
  using FlutterWebRTCBase::local_streams_;
  using FlutterWebRTCBase::local_tracks_;
  using FlutterWebRTCBase::track_closers_;
  using FlutterWebRTCBase::track_stoppers_;
  using FlutterWebRTCBase::video_capturers_;
  // As FlutterWebRTC's destructor does, before libwebrtc's objects go.
  void CloseWorkers() {
    audio_worker_.Close();
    release_worker_.Close();
    capture_worker_.Close();
  }
};

// One capture's parts: a stream with its video track (a camera or a shared screen,
// stopped through its stopper, closer and capturer) and a sound track.
struct Capture {
  Seen stopper;
  Seen closer;
  Seen capturer;
  Seen track;
};

void Make(TestBase& base, Capture& capture) {
  scoped_refptr<RTCMediaStream> stream = new RefCountedObject<Stream>();
  scoped_refptr<RTCVideoTrack> video =
      new RefCountedObject<VideoTrack>("video", &capture.track);
  scoped_refptr<RTCAudioTrack> audio = new RefCountedObject<AudioTrack>("audio");
  stream->AddTrack(video);
  stream->AddTrack(audio);
  base.local_streams_["s"] = stream;
  base.local_tracks_["video"] = video;
  base.local_tracks_["audio"] = audio;
  base.video_capturers_["video"] = new RefCountedObject<Capturer>(&capture.capturer);
  Seen* stopper = &capture.stopper;
  Seen* closer = &capture.closer;
  base.track_stoppers_["video"] = [stopper]() { stopper->Note(); };
  base.track_closers_["video"] = [closer]() {
    std::this_thread::sleep_for(kSlow);
    closer->Note();
  };
}

// Runs the platform thread's queue until [done] or [limit].
bool Pump(Runner& runner, const std::function<bool()>& done, milliseconds limit) {
  const auto end = steady_clock::now() + limit;
  while (!done()) {
    if (steady_clock::now() > end) return false;
    runner.RunAll();
    std::this_thread::sleep_for(milliseconds(5));
  }
  return true;
}

// Calls a dispose and says whether it returned within kPrompt.
bool Prompt(const std::function<void()>& call) {
  const auto start = steady_clock::now();
  call();
  return steady_clock::now() - start < kPrompt;
}

void Disposes() {
  Runner runner;
  TestBase base(&runner);
  FlutterMediaStream media(&base);
  Capture capture;
  Make(base, capture);

  auto video = std::make_shared<Answer>();
  auto audio = std::make_shared<Answer>();
  Check(Prompt([&] {
          media.MediaStreamTrackDispose("video", std::make_unique<Result>(video));
        }),
        "a video track's dispose returns at once");
  Check(capture.stopper.ran && capture.stopper.on_platform,
        "its stopper runs at once, on the platform thread");
  Check(Prompt([&] {
          media.MediaStreamTrackDispose("audio", std::make_unique<Result>(audio));
        }),
        "an audio track's dispose returns at once");
  Check(Pump(runner, [&] { return video->given && audio->given; }, milliseconds(10000)),
        "both track disposes are answered");
  Check(video->ok && video->on_platform, "the video track's answer, on the platform");
  Check(audio->ok && audio->on_platform, "the audio track's answer, on the platform");
  // The capture's lane and the track's last hold take their time (kSlow each).
  Pump(runner,
       [&] { return capture.closer.ran && capture.capturer.ran && capture.track.ran; },
       milliseconds(10000));
  Check(capture.closer.ran && !capture.closer.on_platform,
        "the capture's closer ran off the platform thread");
  Check(capture.capturer.ran && !capture.capturer.on_platform,
        "the capturer stopped off the platform thread");
  Check(capture.track.ran && !capture.track.on_platform,
        "the track's last hold went off the platform thread");
  Check(base.local_tracks_.empty(), "no track kept");
  Check(base.video_capturers_.empty() && base.track_closers_.empty() &&
            base.track_stoppers_.empty(),
        "no capturer, closer or stopper kept");

  // The stream itself, with another capture in it: as quick.
  Capture second;
  {
    scoped_refptr<RTCVideoTrack> again =
        new RefCountedObject<VideoTrack>("video2", &second.track);
    base.local_streams_["s"]->AddTrack(again);
    base.local_tracks_["video2"] = again;
    base.video_capturers_["video2"] = new RefCountedObject<Capturer>(&second.capturer);
    Seen* closer = &second.closer;
    base.track_closers_["video2"] = [closer]() {
      std::this_thread::sleep_for(kSlow);
      closer->Note();
    };
  }
  auto stream = std::make_shared<Answer>();
  Check(Prompt([&] { media.MediaStreamDispose("s", std::make_unique<Result>(stream)); }),
        "a stream's dispose returns at once");
  Check(Pump(runner, [&] { return stream->given; }, milliseconds(10000)),
        "the stream's dispose is answered");
  Check(stream->ok && stream->on_platform, "the stream's answer, on the platform");
  Pump(runner, [&] { return second.capturer.ran && second.closer.ran; },
       milliseconds(10000));
  Check(second.capturer.ran && !second.capturer.on_platform &&
            second.closer.ran && !second.closer.on_platform,
        "the stream's capture stopped off the platform thread");
  Check(Pump(runner, [&] { return second.track.ran.load(); }, milliseconds(10000)) &&
            !second.track.on_platform,
        "the stream's track went off the platform thread");
  Check(base.local_streams_.empty() && base.local_tracks_.empty(),
        "no stream nor track kept");
  base.CloseWorkers();
  runner.RunAll();
}

void HeldReleases(const std::string& release) {
  Runner runner;
  TestBase base(&runner);
  FlutterMediaStream media(&base);
  Capture capture;
  Make(base, capture);

  auto video = std::make_shared<Answer>();
  Check(Prompt([&] {
          media.MediaStreamTrackDispose("video", std::make_unique<Result>(video));
        }),
        "held: the dispose returns at once");
  // The capture's lane is apart from the releases': it stops though they are held.
  Check(Pump(runner,
             [&] { return capture.closer.ran && capture.capturer.ran; },
             milliseconds(5000)),
        "held: the capture stops while the release is held");
  Check(!video->given, "held: no answer while the release is held");
  Check(!capture.track.ran, "held: the track is kept while the release is held");
  // A stream with no track left (a camera's that found none) is answered though the
  // releases are held: opening a camera waits for it.
  base.local_streams_["empty"] = new RefCountedObject<Stream>();
  auto empty = std::make_shared<Answer>();
  Check(Prompt([&] {
          media.MediaStreamDispose("empty", std::make_unique<Result>(empty));
        }),
        "held: an empty stream's dispose returns at once");
  Check(Pump(runner, [&] { return empty->given; }, milliseconds(2000)) && empty->ok &&
            empty->on_platform,
        "held: an empty stream's dispose is answered while the releases are held");
  Check(base.local_streams_.count("empty") == 0, "held: the empty stream is let go of");
  std::FILE* file = std::fopen(release.c_str(), "w");
  if (file != nullptr) std::fclose(file);
  Check(Pump(runner, [&] { return video->given; }, milliseconds(10000)),
        "held: answered once let through");
  Check(video->ok && video->on_platform, "held: the answer, on the platform");
  Check(Pump(runner, [&] { return capture.track.ran.load(); }, milliseconds(10000)) &&
            !capture.track.on_platform,
        "held: the track went off the platform thread");
  base.CloseWorkers();
  runner.RunAll();
}

}  // namespace

// The plugin's base, reduced to what the media stream's dispose uses.
namespace flutter_webrtc_plugin {

FlutterWebRTCBase::FlutterWebRTCBase(BinaryMessenger* messenger,
                                     TextureRegistrar* textures,
                                     TaskRunner* task_runner)
    : messenger_(messenger), task_runner_(task_runner), textures_(textures) {}

FlutterWebRTCBase::~FlutterWebRTCBase() {}

scoped_refptr<RTCMediaStream> FlutterWebRTCBase::MediaStreamForId(const std::string& id,
                                                                  std::string) {
  auto it = local_streams_.find(id);
  return it == local_streams_.end() ? nullptr : it->second;
}

void FlutterWebRTCBase::RemoveMediaTrackForId(const std::string& id) {
  local_tracks_.erase(id);
}

void FlutterWebRTCBase::RemoveStreamForId(const std::string& id) {
  local_streams_.erase(id);
}

void FlutterWebRTCBase::OnPlatform(std::function<void()> task) {
  task_runner_->EnqueueTask(std::move(task));
}

void FlutterWebRTCBase::RunParkedCalls() {
  parked_calls_.RunReady([](std::function<void()> call) { call(); });
}

// Not reached by the dispose: the rest of the media stream's code links against these.
void FlutterWebRTCBase::EnsureWebRTCInitialized(bool, bool) {}

std::string FlutterWebRTCBase::GenerateUUID() {
  return "id";
}

scoped_refptr<RTCMediaTrack> FlutterWebRTCBase::MediaTrackForId(const std::string& id) {
  auto it = local_tracks_.find(id);
  return it == local_tracks_.end() ? nullptr : it->second;
}

scoped_refptr<RTCMediaConstraints> FlutterWebRTCBase::ParseMediaConstraints(
    const EncodableMap&) {
  return nullptr;
}

void FlutterWebRTCBase::SelectRecordingDevice(uint16_t, const std::string&) {}

void OutputKeeper::SendTo(const std::string&) {}

}  // namespace flutter_webrtc_plugin

int main() {
  platform = std::this_thread::get_id();
  Disposes();
  char folder[] = "/tmp/capture-stop-test-XXXXXX";
  if (mkdtemp(folder) == nullptr) {
    std::printf("FAIL: no folder for the gate\n");
    return 1;
  }
  const std::string release = std::string(folder) + "/release";
  // Read by the workers as each base is made.
  setenv("FOGATA_TEST_STALL", "trackDispose,streamDispose", 1);
  setenv("FOGATA_TEST_STALL_RELEASE", release.c_str(), 1);
  HeldReleases(release);
  std::remove(release.c_str());
  rmdir(folder);
  if (failures == 0) std::printf("capture_stop_test: ok\n");
  return failures == 0 ? 0 : 1;
}
