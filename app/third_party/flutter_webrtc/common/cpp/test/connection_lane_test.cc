// A connection's calls off the platform thread, built with ThreadSanitizer by run_tests.sh.
// The plugin's own steps (fogata_connection_lane.h: OnLane, ReadOnStatsLane,
// CloseOnWorker, the functions FlutterWebRTC::OnConnectionLane, ReadStats and
// FlutterPeerConnection::RTCPeerConnectionClose and RTCPeerConnectionDispose run) run here
// with a plugin made for the test around them, against a library of the test's own whose
// every call waits for its signalling thread, which a close of another connection holds as
// long as the test says (a close that stalls). The plugin itself (flutter_webrtc.cc) needs
// libwebrtc's Linux or Windows library and Flutter's engine for those systems, so it is not
// linked here: which method goes to which lane is the plugin's, and is not tested here.
// - a call's calls (a transceiver added, the transceivers and the voice channel's
//   current direction read, a
//   sender's parameters, a direction, an offer, the local description read) wait on the
//   lane, never on the platform thread, which meanwhile answers a mute, a statistics
//   reading at once once four wait for one reading, and parks the calls naming the
//   connection, run in order once the lane gives it back;
// - an answer told while the lane is in the call is given before the calls that waited;
//   one told later from the library's signalling thread (an offer) is given on its own,
//   and the calls after it are not held for it;
// - a statistics reading never waits behind the lane or a close: those waiting as a close
//   or dispose starts and those asked meanwhile are answered at once that it is closing;
// - a dispose closes the connection on the release worker, never on the platform thread,
//   and lets go of its observer on the platform thread once closed.
// Plain C++, no libwebrtc.

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <thread>
#include <vector>

#include "fogata_connection_lane.h"

using flutter_webrtc_plugin::AudioWorker;
using flutter_webrtc_plugin::CloseOnWorker;
using flutter_webrtc_plugin::ParkedCalls;
using flutter_webrtc_plugin::PlatformTask;
using flutter_webrtc_plugin::ReadOnStatsLane;
using flutter_webrtc_plugin::StatsReadings;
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

// The platform thread's task queue (the main thread runs it).
class Runner {
 public:
  void Post(std::function<void()> task) {
    std::lock_guard<std::mutex> guard(lock_);
    tasks_.push_back(std::move(task));
  }
  bool RunQueued() {
    std::deque<std::function<void()>> now;
    {
      std::lock_guard<std::mutex> guard(lock_);
      now.swap(tasks_);
    }
    for (auto& task : now) task();
    return !now.empty();
  }

 private:
  std::mutex lock_;
  std::deque<std::function<void()>> tasks_;
};

// Stands for libwebrtc: every call waits for its signalling thread, which [Hold] keeps
// (a close of another connection that stalls) until [Let]. A call on the platform thread
// is counted: none may happen.
class Library {
 public:
  void Hold() {
    std::lock_guard<std::mutex> guard(lock_);
    held_ = true;
  }
  void Let() {
    {
      std::lock_guard<std::mutex> guard(lock_);
      held_ = false;
    }
    wake_.notify_all();
  }
  // A call into the library named [what]: waits while the signalling thread is held.
  void Call(const std::string& what) {
    if (OnPlatformThread()) on_platform++;
    std::unique_lock<std::mutex> guard(lock_);
    wake_.wait(guard, [this] { return !held_; });
    calls_.push_back(what);
  }
  std::vector<std::string> calls() {
    std::lock_guard<std::mutex> guard(lock_);
    return calls_;
  }
  // The signalling thread answering later, as an offer's answer comes.
  void Later(std::function<void()> answer) {
    std::lock_guard<std::mutex> guard(lock_);
    later_.emplace_back([answer = std::move(answer)]() {
      std::this_thread::sleep_for(milliseconds(30));
      answer();
    });
  }
  void Join() {
    std::vector<std::thread> later;
    {
      std::lock_guard<std::mutex> guard(lock_);
      later.swap(later_);
    }
    for (auto& thread : later) thread.join();
  }
  std::atomic<int> on_platform{0};

 private:
  std::mutex lock_;
  std::condition_variable wake_;
  bool held_ = false;
  std::vector<std::string> calls_;
  std::vector<std::thread> later_;
};

struct Outcome {
  std::string value;
};

// A connection, held by the lanes; its last hold let go of off the platform thread.
struct Connection {
  explicit Connection(std::string id) : id(std::move(id)) {}
  ~Connection() {
    if (OnPlatformThread()) released_on_platform++;
  }
  std::string id;
  static std::atomic<int> released_on_platform;
};
std::atomic<int> Connection::released_on_platform{0};

// The plugin's parts as FlutterWebRTC puts them together.
class Plugin {
 public:
  Plugin(Library* library, Runner* runner) : library_(library), runner_(runner) {}
  ~Plugin() { Go(); }

  void Go() {
    sender_worker_.Close();
    stats_worker_.Close();
    release_worker_.Close();
  }

  void Add(const std::string& id) {
    connections_[id] = std::make_shared<Connection>(id);
    observers_.insert(id);
  }

  // As HandleMethodCall: a mute and a reading never park; the rest naming a busy
  // connection does.
  void Handle(const std::string& method, const std::string& id, const std::string& tag) {
    check(OnPlatformThread(), method + " asked off the platform thread");
    if (method != "mediaStreamTrackSetEnable" && method != "getStats") {
      const std::vector<std::string> keys{id};
      if (parked_.MustWait(keys)) {
        parked_.Park(keys, [this, method, id, tag]() { Dispatch(method, id, tag); });
        return;
      }
    }
    Dispatch(method, id, tag);
  }

  std::vector<std::string> answers;  // platform thread only, in the order given
  ParkedCalls<std::function<void()>> parked_;
  StatsReadings<std::string> readings_;
  std::map<std::string, std::shared_ptr<Connection>> connections_;
  std::set<std::string> observers_;

 private:
  void Answer(const std::string& tag, const std::string& value) {
    check(OnPlatformThread(), tag + " answered off the platform thread");
    answers.push_back(tag + "=" + value);
  }

  void Dispatch(const std::string& method, const std::string& id, const std::string& tag) {
    if (method == "mediaStreamTrackSetEnable") {
      // The track only, which no lane changes.
      Answer(tag, "ok");
      return;
    }
    auto it = connections_.find(id);
    std::shared_ptr<Connection> pc = it == connections_.end() ? nullptr : it->second;
    if (method == "getStats") {
      if (pc == nullptr) return Answer(tag, "null");
      ReadStats(id, pc, tag);
    } else if (method == "peerConnectionClose") {
      Close(id, pc, tag);
    } else if (method == "peerConnectionDispose") {
      Dispose(id, pc, tag);
    } else if (method == "createOffer") {
      // Answered later, from the library's signalling thread.
      OnLane(method, id, pc, tag, [this](Connection*, std::function<void(Outcome)> told) {
        library_->Call("createOffer");
        library_->Later([told]() { told(Outcome{"offer"}); });
      });
    } else {
      // A sender's parameters, a direction, a description set: answered in the call.
      OnLane(method, id, pc, tag,
             [this, method](Connection*, std::function<void(Outcome)> told) {
               library_->Call(method);
               told(Outcome{"ok"});
             });
    }
  }

  using LaneCall = std::function<void(Connection*, std::function<void(Outcome)>)>;

  PlatformTask Poster() {
    Runner* runner = runner_;
    return [runner](std::function<void()> task) { runner->Post(std::move(task)); };
  }

  // FlutterWebRTC::OnConnectionLane's steps (fogata_connection_lane.h).
  void OnLane(const std::string& name, const std::string& id,
              std::shared_ptr<Connection> pc, const std::string& tag, LaneCall call) {
    flutter_webrtc_plugin::OnLane<Outcome, Connection>(
        sender_worker_, parked_, name, id, std::move(pc),
        [call](Connection& lent, std::function<void(Outcome)> told) {
          call(&lent, std::move(told));
        },
        [this, tag](const Outcome& outcome) { Answer(tag, outcome.value); }, Poster(),
        Poster(), [this]() { RunParked(); });
  }

  // FlutterWebRTC::ReadStats's steps.
  void ReadStats(const std::string& id, std::shared_ptr<Connection> pc,
                 const std::string& tag) {
    ReadOnStatsLane<Outcome, std::string, Connection>(
        readings_, stats_worker_, id, "", tag, std::move(pc),
        [this](Connection&, std::function<void(Outcome)> told) {
          library_->Call("getStats");
          told(Outcome{"stats"});
        },
        [this](const std::string& waiting, const Outcome& outcome) {
          Answer(waiting, outcome.value);
        },
        [this](const std::string& waiting, const std::string& why) {
          Answer(waiting, why == "the connection is being closed" ? "closing" : "busy");
        },
        Poster());
  }

  // FlutterPeerConnection::RTCPeerConnectionClose's steps: the close stalls as long as
  // the library's signalling thread is held.
  void Close(const std::string& id, std::shared_ptr<Connection> pc, const std::string& tag) {
    if (pc == nullptr) return Answer(tag, "ok");
    CloseOnWorker<std::string, Connection>(
        release_worker_, parked_, readings_, "peerConnectionClose", id, id, std::move(pc),
        [this, id](Connection&) { library_->Call("close " + id); },
        [this, id, tag](Connection& closed) {
          auto entry = connections_.find(id);
          if (entry != connections_.end() && entry->second.get() == &closed) {
            connections_.erase(entry);
          }
          Answer(tag, "ok");
        },
        [this](const std::string& waiting) { Answer(waiting, "closing"); }, Poster(),
        [this]() { RunParked(); });
  }

  // FlutterPeerConnection::RTCPeerConnectionDispose's steps.
  void Dispose(const std::string& id, std::shared_ptr<Connection> pc,
               const std::string& tag) {
    if (observers_.count(id) == 0) return Answer(tag, "ok");
    if (pc == nullptr) pc = std::make_shared<Connection>(id);  // found by its observer
    CloseOnWorker<std::string, Connection>(
        release_worker_, parked_, readings_, "peerConnectionDispose", id, id, std::move(pc),
        [this, id](Connection&) { library_->Call("dispose " + id); },
        [this, id, tag](Connection&) {
          observers_.erase(id);
          Answer(tag, "ok");
        },
        [this](const std::string& waiting) { Answer(waiting, "closing"); }, Poster(),
        [this]() { RunParked(); });
  }

  void RunParked() {
    parked_.RunReady([](std::function<void()> call) { call(); });
  }

  Library* library_;
  Runner* runner_;
  AudioWorker sender_worker_;
  AudioWorker stats_worker_;
  AudioWorker release_worker_;
};

bool PumpUntil(Runner& runner, const std::function<bool()>& done) {
  const auto guard = std::chrono::steady_clock::now() + std::chrono::seconds(30);
  while (!done()) {
    if (std::chrono::steady_clock::now() > guard) return false;
    if (!runner.RunQueued()) std::this_thread::sleep_for(milliseconds(1));
  }
  return true;
}

void PumpFor(Runner& runner, int ms) {
  const auto end = std::chrono::steady_clock::now() + milliseconds(ms);
  while (std::chrono::steady_clock::now() < end) {
    if (!runner.RunQueued()) std::this_thread::sleep_for(milliseconds(1));
  }
}

bool Has(const std::vector<std::string>& list, const std::string& item) {
  for (const auto& entry : list) {
    if (entry == item) return true;
  }
  return false;
}

int IndexOf(const std::vector<std::string>& list, const std::string& item) {
  for (size_t i = 0; i < list.size(); i++) {
    if (list[i] == item) return static_cast<int>(i);
  }
  return -1;
}

// A mute's calls held on the lane by a stalled signalling thread: the platform thread
// answers a mute and the readings beyond four at once, parks the next call of the
// connection, and runs it after the held one once the stall ends.
void LaneHeldPlatformAnswers() {
  Library library;
  Runner runner;
  {
    Plugin plugin(&library, &runner);
    plugin.Add("a");
    library.Hold();
    plugin.Handle("rtpSenderSetParameters", "a", "encoding");
    plugin.Handle("rtpTransceiverSetDirection", "a", "direction");
    for (int i = 0; i < 10; i++) plugin.Handle("getStats", "a", "stats" + std::to_string(i));
    plugin.Handle("mediaStreamTrackSetEnable", "a", "mute");
    PumpFor(runner, 100);
    check(Has(plugin.answers, "mute=ok"), "a mute is answered while the lane is held");
    int busy = 0;
    for (const auto& answer : plugin.answers) {
      if (answer.find("=busy") != std::string::npos) busy++;
    }
    check(busy == 6, "the readings beyond four are answered at once (" +
                         std::to_string(busy) + ")");
    check(plugin.readings_.waiting() == 4, "four readings wait");
    check(plugin.parked_.waiting() == 1, "only the direction waits for the lane, no reading");
    check(!Has(plugin.answers, "encoding=ok"), "the held call is not answered yet");
    library.Let();
    check(PumpUntil(runner,
                    [&] {
                      return Has(plugin.answers, "direction=ok") &&
                             Has(plugin.answers, "stats0=stats");
                    }),
          "everything is answered once the stall ends");
    check(IndexOf(plugin.answers, "encoding=ok") < IndexOf(plugin.answers, "direction=ok"),
          "the calls of a connection are answered in the order asked");
    const auto calls = library.calls();
    check(IndexOf(calls, "rtpSenderSetParameters") <
              IndexOf(calls, "rtpTransceiverSetDirection"),
          "the calls of a connection reach the library in the order asked");
    int stats = 0;
    for (const auto& answer : plugin.answers) {
      if (answer.find("=stats") != std::string::npos) stats++;
    }
    check(stats == 4, "the four waiting readings get the one reading");
  }
  library.Join();
  check(library.on_platform == 0, "no library call on the platform thread");
}

// A transceiver added (a first offer) and what a mute and its renegotiation read (the
// transceivers, the voice channel's current direction, the local description) with the
// library's signalling thread held: the
// platform thread answers a mute meanwhile, and the reads answer in order after.
void MuteReadsOnLane() {
  Library library;
  Runner runner;
  {
    Plugin plugin(&library, &runner);
    plugin.Add("a");
    library.Hold();
    plugin.Handle("addTransceiver", "a", "added");
    plugin.Handle("getTransceivers", "a", "channels");
    plugin.Handle("rtpTransceiverGetCurrentDirection", "a", "current");
    plugin.Handle("getLocalDescription", "a", "local");
    plugin.Handle("mediaStreamTrackSetEnable", "a", "mute");
    PumpFor(runner, 50);
    check(Has(plugin.answers, "mute=ok") && plugin.answers.size() == 1,
          "a mute is answered while the reads wait for the held library");
    library.Let();
    check(PumpUntil(runner, [&] { return Has(plugin.answers, "local=ok"); }),
          "the reads answer once the stall ends");
    check(IndexOf(plugin.answers, "added=ok") < IndexOf(plugin.answers, "channels=ok") &&
              IndexOf(plugin.answers, "channels=ok") < IndexOf(plugin.answers, "current=ok") &&
              IndexOf(plugin.answers, "current=ok") < IndexOf(plugin.answers, "local=ok"),
          "the reads answer in the order asked");
  }
  library.Join();
  check(library.on_platform == 0, "no read on the platform thread");
}

// An offer answered from the library's signalling thread after the lane left the call:
// the call after it is not held for the answer, and both are answered.
void LateAnswerOnItsOwn() {
  Library library;
  Runner runner;
  {
    Plugin plugin(&library, &runner);
    plugin.Add("a");
    plugin.Handle("createOffer", "a", "offer");
    plugin.Handle("rtpTransceiverSetDirection", "a", "direction");
    check(PumpUntil(runner,
                    [&] {
                      return Has(plugin.answers, "offer=offer") &&
                             Has(plugin.answers, "direction=ok");
                    }),
          "a late answer and the call after it are answered");
    check(IndexOf(plugin.answers, "direction=ok") < IndexOf(plugin.answers, "offer=offer"),
          "the call after an offer does not wait for the offer's late answer");
    check(!plugin.parked_.IsBusy("a"), "the connection is given back");
    library.Join();
  }
  check(library.on_platform == 0, "no library call on the platform thread");
}

// A close that stalls: the readings waiting as it starts and those asked meanwhile are
// answered at once, a dispose of it waits parked, a mute is answered, and a dispose of
// another connection closes that one on the release worker, never on the platform thread.
void StalledCloseAndDispose() {
  Library library;
  Runner runner;
  Connection::released_on_platform = 0;
  {
    Plugin plugin(&library, &runner);
    plugin.Add("b");
    plugin.Add("c");
    library.Hold();
    plugin.Handle("getStats", "b", "before");
    PumpFor(runner, 20);
    check(plugin.readings_.waiting() == 1, "a reading waits for the held library");
    plugin.Handle("peerConnectionClose", "b", "close");
    check(Has(plugin.answers, "before=closing"),
          "a reading waiting as the close starts is answered at once");
    plugin.Handle("getStats", "b", "during");
    check(Has(plugin.answers, "during=closing"),
          "a reading asked during the close is answered at once");
    plugin.Handle("peerConnectionDispose", "b", "dispose-b");
    plugin.Handle("peerConnectionDispose", "c", "dispose-c");
    plugin.Handle("getStats", "c", "during-c");
    plugin.Handle("mediaStreamTrackSetEnable", "b", "mute");
    PumpFor(runner, 50);
    check(Has(plugin.answers, "mute=ok"), "a mute is answered while a close stalls");
    check(Has(plugin.answers, "during-c=closing"),
          "a reading of a connection being disposed is answered at once");
    check(plugin.parked_.waiting() == 1, "the dispose of the closing connection waits");
    check(!Has(plugin.answers, "dispose-c=ok"),
          "the other dispose waits on the release worker, behind the close");
    library.Let();
    check(PumpUntil(runner,
                    [&] {
                      return Has(plugin.answers, "close=ok") &&
                             Has(plugin.answers, "dispose-b=ok") &&
                             Has(plugin.answers, "dispose-c=ok");
                    }),
          "the close and both disposes end once the stall ends");
    check(IndexOf(plugin.answers, "close=ok") < IndexOf(plugin.answers, "dispose-b=ok"),
          "a dispose waiting for a close comes after it");
    check(plugin.observers_.empty(), "both observers are let go of");
    check(!plugin.readings_.IsClosing("b") && !plugin.readings_.IsClosing("c"),
          "the readings of both are taken again after");
    // Before the test's plugin goes, as its maps then go on the platform thread.
    check(Connection::released_on_platform == 0,
          "no connection let go of on the platform thread");
  }
  library.Join();
  check(library.on_platform == 0, "no close or dispose on the platform thread");
}

}  // namespace

int main() {
  platform_thread = std::this_thread::get_id();
  LaneHeldPlatformAnswers();
  MuteReadsOnLane();
  LateAnswerOnItsOwn();
  StalledCloseAndDispose();
  if (failures != 0) {
    std::printf("connection_lane_test: %d failed\n", failures);
    return 1;
  }
  std::printf("connection_lane_test: ok\n");
  return 0;
}
