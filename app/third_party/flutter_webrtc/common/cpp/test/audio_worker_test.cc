// The microphone's calls off the platform thread (include/fogata_audio_worker.h) and
// the calls that wait for what the worker has (fogata_parked_calls.h), built with
// ThreadSanitizer by run_tests.sh. A plugin made for the test does what the plugin does
// (flutter_media_stream.cc, flutter_peerconnection.cc): a job on the worker makes or
// lets go of objects that stand for libwebrtc's, keeps them, and posts its result to a
// platform thread of the test's own (the main thread, running a task queue as the
// plugin's task runner does), which alone changes the maps, answers and gives back what
// it borrowed. The test stall gate (FOGATA_TEST_STALL) holds a call as libwebrtc stalls
// one:
// - a held trackDispose leaves a mute (mediaStreamTrackSetEnable) answered, at once, and
//   a microphone opened after it (the opens' lane is apart from the releases'), whose
//   own mute is answered too; it holds every later release and every call naming its
//   stream behind it, which all run, in the order asked, once released;
// - the calls of each lane are answered in the order asked whatever each takes (FIFO),
//   every map change and answer on the platform thread, every libwebrtc object let go
//   of on the worker that kept it;
// - the plugin going while a call is held or running ends the worker without a limit,
//   lets go of everything before libwebrtc ends, and answers nothing after.
// Plain C++, no libwebrtc.

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <random>
#include <string>
#include <thread>
#include <vector>

#include <unistd.h>

#include "fogata_answer_gate.h"
#include "fogata_audio_worker.h"
#include "fogata_parked_calls.h"
#include "task_runner.h"

using flutter_webrtc_plugin::AnswerGate;
using flutter_webrtc_plugin::AnswerIfOpen;
using flutter_webrtc_plugin::AudioWorker;
using flutter_webrtc_plugin::CloseGate;
using flutter_webrtc_plugin::ParkedCalls;
using std::chrono::milliseconds;

namespace {

int failures = 0;

void check(bool ok, const std::string& what) {
  if (!ok) {
    std::printf("FAIL: %s\n", what.c_str());
    failures++;
  }
}

std::thread::id platform_thread;

bool OnPlatformThread() {
  return std::this_thread::get_id() == platform_thread;
}

// Stands for libwebrtc: its objects' last hold must not be let go of on the platform
// thread (it waits for the signalling thread there), nor after libwebrtc ended.
struct Library {
  std::atomic<bool> ended{false};
  std::atomic<int> made{0};
  std::atomic<int> released{0};
  std::atomic<int> late{0};
  std::atomic<int> on_platform{0};
  // Off once the test's plugin went: the maps it held are let go of on the platform
  // thread then, as the plugin's are as it goes.
  std::atomic<bool> watching{true};
};

struct Object {
  Object(Library* library, std::string id) : library(library), id(std::move(id)) {
    library->made++;
  }
  ~Object() {
    if (library->ended) library->late++;
    if (library->watching && OnPlatformThread()) library->on_platform++;
    library->released++;
  }
  Library* library;
  std::string id;
  std::string stream;  // a track's stream
  std::atomic<bool> enabled{true};
};
using Ref = std::shared_ptr<Object>;

// The plugin's task runner: tasks run on the platform thread, in the order queued.
class Runner : public TaskRunner {
 public:
  void EnqueueTask(TaskClosure task) override {
    std::lock_guard<std::mutex> guard(lock_);
    tasks_.push_back(std::move(task));
  }
  // Runs the tasks queued so far; whether there were any.
  bool RunQueued() {
    std::deque<TaskClosure> now;
    {
      std::lock_guard<std::mutex> guard(lock_);
      now.swap(tasks_);
    }
    for (auto& task : now) task();
    return !now.empty();
  }
  // As the plugin's runner goes: tasks never run are let go of.
  void Drop() {
    std::lock_guard<std::mutex> guard(lock_);
    tasks_.clear();
  }

 private:
  std::mutex lock_;
  std::deque<TaskClosure> tasks_;
};

// The plugin, reduced to the microphone's calls. Platform thread only, but for the jobs.
class Plugin {
 public:
  Plugin(Library* library, Runner* runner) : library_(library), runner_(runner) {}

  // getUserMedia with the microphone: a stream and its track, made on the worker.
  void GetUserMedia(const std::string& tag, int work_ms) {
    struct Opened {
      Ref stream;
      Ref track;
    };
    auto opened = std::make_shared<Opened>();
    const std::string stream_id = "stream-" + tag;
    Plugin* plugin = this;
    worker_.Post("getUserMedia", [plugin, opened, stream_id, tag, work_ms]() {
      plugin->check_worker(plugin->worker_, "getUserMedia");
      std::this_thread::sleep_for(milliseconds(work_ms));
      opened->stream = std::make_shared<Object>(plugin->library_, stream_id);
      opened->track = std::make_shared<Object>(plugin->library_, "track-" + tag);
      opened->track->stream = stream_id;
      Opened* made = opened.get();
      const uint64_t token = plugin->worker_.Keep(opened);
      plugin->OnPlatform([plugin, made, token, stream_id]() {
        plugin->tracks_[made->track->id] = made->track;
        plugin->streams_[stream_id] = made->stream;
        plugin->Answered("open:" + made->track->id);
        plugin->worker_.Release(token);
      });
    });
  }

  // trackDispose of an audio track, on the release worker: its stream is that worker's
  // until the answer.
  void TrackDispose(const std::string& track_id, int work_ms) {
    struct Disposed {
      Ref track;
    };
    auto disposed = std::make_shared<Disposed>();
    std::vector<std::string> keys;
    auto found = tracks_.find(track_id);
    if (found != tracks_.end()) {
      disposed->track = found->second;
      keys.push_back("stream:" + found->second->stream);
    }
    for (const auto& key : keys) parked_.Busy(key);
    Plugin* plugin = this;
    release_worker_.Post("trackDispose", [plugin, disposed, track_id, keys, work_ms]() {
      plugin->check_worker(plugin->release_worker_, "trackDispose");
      std::this_thread::sleep_for(milliseconds(work_ms));
      Disposed* done = disposed.get();
      const uint64_t token = plugin->release_worker_.Keep(disposed);
      plugin->OnPlatform([plugin, done, token, track_id, keys]() {
        auto entry = plugin->tracks_.find(track_id);
        // Erased only if still the object the dispose was asked for.
        if (entry != plugin->tracks_.end() && entry->second == done->track) {
          plugin->tracks_.erase(entry);
        }
        for (const auto& key : keys) plugin->parked_.Settle(key);
        plugin->Answered("dispose:" + track_id);
        plugin->release_worker_.Release(token);
        plugin->parked_.RunReady([](std::function<void()> call) { call(); });
      });
    });
  }

  // selectAudioInput: no map, answered in turn.
  void SelectAudioInput(const std::string& id, int work_ms) {
    Plugin* plugin = this;
    worker_.Post("selectAudioInput", [plugin, id, work_ms]() {
      plugin->check_worker(plugin->worker_, "selectAudioInput");
      std::this_thread::sleep_for(milliseconds(work_ms));
      plugin->OnPlatform([plugin, id]() { plugin->Answered("select:" + id); });
    });
  }

  // mediaStreamTrackSetEnable: on the platform thread, never waiting.
  void SetEnable(const std::string& track_id, bool on) {
    auto found = tracks_.find(track_id);
    if (found != tracks_.end()) found->second->enabled = on;
    Answered("mute:" + track_id);
  }

  // A call naming a stream (mediaStreamGetTracks): waits while the worker has it.
  void StreamCall(const std::string& stream_id) {
    std::vector<std::string> keys = {"stream:" + stream_id};
    Plugin* plugin = this;
    auto run = [plugin, stream_id]() { plugin->Answered("tracks:" + stream_id); };
    if (parked_.MustWait(keys)) {
      parked_.Park(keys, run);
      return;
    }
    run();
  }

  // As ~FlutterWebRTC: the gate closed, then the workers.
  void Go() {
    CloseGate(*gate_);
    worker_.Close();
    release_worker_.Close();
  }

  const std::vector<std::string>& answers() const { return answers_; }
  Ref Track(const std::string& id) {
    auto found = tracks_.find(id);
    return found == tracks_.end() ? nullptr : found->second;
  }
  size_t waiting() const { return parked_.waiting(); }

 private:
  void check_worker(const AudioWorker& worker, const std::string& what) {
    ::check(worker.OnWorker() && !OnPlatformThread(), what + " ran off its worker");
  }

  // As FlutterWebRTCBase::OnPlatform.
  void OnPlatform(std::function<void()> task) {
    std::shared_ptr<AnswerGate> gate = gate_;
    Runner* runner = runner_;
    AnswerIfOpen(*gate, [&] {
      runner->EnqueueTask([gate, task = std::move(task)]() {
        {
          std::lock_guard<std::mutex> guard(gate->lock);
          if (!gate->open) return;
        }
        task();
      });
    });
  }

  void Answered(const std::string& what) {
    ::check(OnPlatformThread(), what + " answered off the platform thread");
    answers_.push_back(what);
  }

  Library* library_;
  Runner* runner_;
  std::shared_ptr<AnswerGate> gate_ = std::make_shared<AnswerGate>();
  // Platform thread only.
  std::map<std::string, Ref> tracks_;
  std::map<std::string, Ref> streams_;
  std::vector<std::string> answers_;
  ParkedCalls<std::function<void()>> parked_;
  // Last, so that they go first (they also close in Go): the opens' lane and the
  // releases' (flutter_webrtc_base.h's audio_worker_ and release_worker_).
  AudioWorker worker_;
  AudioWorker release_worker_;
};

// Runs the platform thread's tasks until [done], or fails after a test-only guard so a
// broken build fails instead of hanging (the code under test has no limit of its own).
bool PumpUntil(Runner& runner, const std::function<bool()>& done) {
  const auto guard = std::chrono::steady_clock::now() + std::chrono::seconds(30);
  while (!done()) {
    if (std::chrono::steady_clock::now() > guard) return false;
    if (!runner.RunQueued()) std::this_thread::sleep_for(milliseconds(1));
  }
  return true;
}

// Runs the platform thread's tasks for [ms].
void PumpFor(Runner& runner, int ms) {
  const auto end = std::chrono::steady_clock::now() + milliseconds(ms);
  while (std::chrono::steady_clock::now() < end) {
    if (!runner.RunQueued()) std::this_thread::sleep_for(milliseconds(1));
  }
}

std::string release_path;

void Stall(const char* names) {
  if (names == nullptr) {
    unsetenv("FOGATA_TEST_STALL");
    unsetenv("FOGATA_TEST_STALL_RELEASE");
    return;
  }
  setenv("FOGATA_TEST_STALL", names, 1);
  setenv("FOGATA_TEST_STALL_RELEASE", release_path.c_str(), 1);
  unlink(release_path.c_str());
}

void Release() {
  std::FILE* file = std::fopen(release_path.c_str(), "w");
  if (file != nullptr) std::fclose(file);
}

// A held trackDispose leaves the mute answered, and a microphone opened after it; the
// releases after it wait, in order.
void HeldDisposeLeavesMuteAnswered() {
  Library library;
  Runner runner;
  Stall("trackDispose");
  {
    Plugin plugin(&library, &runner);
    plugin.GetUserMedia("a", 0);
    check(PumpUntil(runner, [&] { return plugin.answers().size() == 1; }),
          "held: the microphone opened");
    std::weak_ptr<Object> track = plugin.Track("track-a");
    // The mute: answered at once, on the platform thread, the track still the plugin's.
    plugin.SetEnable("track-a", false);
    check(plugin.answers().size() == 2 && plugin.answers()[1] == "mute:track-a",
          "held: the mute answered");
    check(!plugin.Track("track-a")->enabled, "held: the mute reached the track");
    plugin.TrackDispose("track-a", 0);
    // The unmute: another microphone opens, and its input is chosen, while the dispose
    // is held.
    plugin.GetUserMedia("b", 0);
    plugin.SelectAudioInput("mic", 0);
    check(PumpUntil(runner, [&] { return plugin.answers().size() == 4; }),
          "held: the next microphone opened while the dispose is held");
    check(plugin.answers()[2] == "open:track-b" && plugin.answers()[3] == "select:mic",
          "held: the opens answered in the order asked");
    // The mute after it, and its close, held behind the first.
    plugin.SetEnable("track-b", false);
    check(plugin.answers().size() == 5 && plugin.answers()[4] == "mute:track-b",
          "held: the second mute answered while the first dispose is held");
    plugin.TrackDispose("track-b", 0);
    // A call naming the held dispose's stream waits.
    plugin.StreamCall("stream-a");
    PumpFor(runner, 200);
    check(plugin.answers().size() == 5 && plugin.waiting() == 1,
          "held: the releases and the call naming the stream wait");
    Release();
    check(PumpUntil(runner, [&] { return plugin.answers().size() == 8; }),
          "held: all answered once released");
    const std::vector<std::string> expected = {
        "open:track-a",    "mute:track-a",    "open:track-b",    "select:mic",
        "mute:track-b",    "dispose:track-a", "tracks:stream-a", "dispose:track-b"};
    check(plugin.answers() == expected, "held: answered in the order asked");
    check(plugin.Track("track-a") == nullptr && plugin.Track("track-b") == nullptr,
          "held: the disposes applied");
    plugin.Go();
    check(track.expired(), "held: the disposed track let go of");
    library.watching = false;
  }
  library.ended = true;
  runner.Drop();
  check(library.made == library.released, "held: every object let go of");
  check(library.on_platform == 0, "held: nothing let go of on the platform thread");
  check(library.late == 0, "held: nothing let go of after libwebrtc ended");
  Stall(nullptr);
}

// Each lane answers in the order asked, whatever each call takes.
void FirstInFirstOut() {
  std::mt19937 random(11);
  for (int round = 0; round < 20; round++) {
    Library library;
    Runner runner;
    {
      Plugin plugin(&library, &runner);
      std::vector<std::string> expected;
      std::vector<std::string> open;  // tracks answered, not disposed
      int asked = 0;
      for (int i = 0; i < 30; i++) {
        const int work = static_cast<int>(random() % 3);
        switch (random() % 4) {
          case 0:
          case 1: {
            const std::string tag = std::to_string(round) + "-" + std::to_string(i);
            plugin.GetUserMedia(tag, work);
            expected.push_back("open:track-" + tag);
            asked++;
            break;
          }
          case 2:
            plugin.SelectAudioInput(std::to_string(i), work);
            expected.push_back("select:" + std::to_string(i));
            asked++;
            break;
          case 3:
            // As Dart does: a track is disposed of once its open was answered.
            if (!open.empty()) {
              const std::string id = open.back();
              open.pop_back();
              plugin.TrackDispose(id, work);
              expected.push_back("dispose:" + id);
              asked++;
            }
            break;
        }
        // Now and then the platform thread runs what came back meanwhile.
        if (random() % 3 == 0) {
          const size_t before = plugin.answers().size();
          runner.RunQueued();
          for (size_t a = before; a < plugin.answers().size(); a++) {
            if (plugin.answers()[a].rfind("open:", 0) == 0) {
              open.push_back(plugin.answers()[a].substr(5));
            }
          }
        }
      }
      check(PumpUntil(runner,
                      [&] { return static_cast<int>(plugin.answers().size()) == asked; }),
            "fifo: everything answered");
      // The opens (and inputs chosen) in the order asked, and the releases.
      auto lane = [](const std::vector<std::string>& all, bool releases) {
        std::vector<std::string> some;
        for (const auto& a : all) {
          if ((a.rfind("dispose:", 0) == 0) == releases) some.push_back(a);
        }
        return some;
      };
      check(lane(plugin.answers(), false) == lane(expected, false),
            "fifo: the opens answered in the order asked");
      check(lane(plugin.answers(), true) == lane(expected, true),
            "fifo: the releases answered in the order asked");
      plugin.Go();
      library.watching = false;
    }
    library.ended = true;
    runner.Drop();
    check(library.made == library.released, "fifo: every object let go of");
    check(library.on_platform == 0, "fifo: nothing let go of on the platform thread");
    check(library.late == 0, "fifo: nothing let go of after libwebrtc ended");
  }
}

// The plugin goes while a call is held, with more queued, and while one runs.
void GoingWhileHeldOrRunning() {
  {
    Library library;
    Runner runner;
    Stall("getUserMedia");
    {
      Plugin plugin(&library, &runner);
      plugin.SelectAudioInput("x", 0);
      check(PumpUntil(runner, [&] { return plugin.answers().size() == 1; }),
            "going: the first call answered");
      plugin.GetUserMedia("held", 0);
      plugin.SelectAudioInput("y", 0);
      PumpFor(runner, 100);
      // No release file: only the plugin going ends the hold.
      plugin.Go();
      PumpFor(runner, 50);
      check(plugin.answers().size() == 1, "going: nothing answered once the plugin went");
      library.watching = false;
    }
    library.ended = true;
    runner.Drop();
    check(library.made == 0, "going: the held call made nothing");
    Stall(nullptr);
  }
  {
    Library library;
    Runner runner;
    {
      Plugin plugin(&library, &runner);
      // Its call takes 300 ms: the plugin going waits for it, with no limit.
      plugin.GetUserMedia("slow", 300);
      plugin.GetUserMedia("queued", 0);
      std::this_thread::sleep_for(milliseconds(50));
      plugin.Go();
      PumpFor(runner, 50);
      check(plugin.answers().empty(), "going: the slow call's answer dropped");
      library.watching = false;
    }
    library.ended = true;
    runner.Drop();
    check(library.made == 2, "going: the running call ended, the queued one never ran");
    check(library.made == library.released,
          "going: what the running call made let go of");
    check(library.on_platform == 0, "going: nothing let go of on the platform thread");
    check(library.late == 0, "going: nothing let go of after libwebrtc ended");
  }
}

// The waiting calls' order (fogata_parked_calls.h) on its own.
void ParkedOrder() {
  ParkedCalls<std::function<void()>> parked;
  std::vector<std::string> ran;
  parked.Busy("stream:s");
  check(parked.MustWait({"stream:s"}), "parked: a busy stream waits");
  check(!parked.MustWait({"connection:c"}), "parked: a free connection goes on");
  parked.Park({"stream:s"}, [&] {
    ran.push_back("a");
    // A dispose that waited lends the stream again.
    parked.Busy("stream:s");
  });
  parked.Park({"stream:s", "connection:c"}, [&] { ran.push_back("b"); });
  check(parked.MustWait({"connection:c"}),
        "parked: a connection a waiting call names waits behind it");
  parked.Park({"connection:c"}, [&] { ran.push_back("c"); });
  parked.Park({"connection:d"}, [&] { ran.push_back("d"); });
  parked.RunReady([](std::function<void()> call) { call(); });
  check(ran == std::vector<std::string>{"d"}, "parked: only the free one ran");
  parked.Settle("stream:s");
  parked.RunReady([](std::function<void()> call) { call(); });
  check(ran == (std::vector<std::string>{"d", "a"}),
        "parked: the first ran, lending the stream again");
  parked.Settle("stream:s");
  parked.RunReady([](std::function<void()> call) { call(); });
  check(ran == (std::vector<std::string>{"d", "a", "b", "c"}),
        "parked: the rest in the order asked");
  check(parked.waiting() == 0, "parked: none left");
}

}  // namespace

int main() {
  platform_thread = std::this_thread::get_id();
  char folder[] = "/tmp/fogata-audio-worker-XXXXXX";
  if (mkdtemp(folder) == nullptr) {
    std::printf("FAIL: no folder for the release file\n");
    return 1;
  }
  release_path = std::string(folder) + "/release";
  HeldDisposeLeavesMuteAnswered();
  FirstInFirstOut();
  GoingWhileHeldOrRunning();
  ParkedOrder();
  unlink(release_path.c_str());
  rmdir(folder);
  if (failures == 0) std::printf("audio worker: all passed\n");
  return failures == 0 ? 0 : 1;
}
