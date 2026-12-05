#ifndef FOGATA_AUDIO_WORKER_H_
#define FOGATA_AUDIO_WORKER_H_

// Fogata: the microphone's calls into libwebrtc, off the platform thread. getUserMedia's
// microphone, selectAudioInput, an audio track's or an audio stream's dispose and a
// connection's close wait in libwebrtc for its signalling, worker and network threads
// (the audio device is driven on the network thread); one of them stalled froze the
// platform thread, a mute included (mediaStreamTrackSetEnable), and every later
// microphone call with it. They run here instead, on threads of the plugin's own, one
// after the other in the order asked on each: the plugin has two (flutter_webrtc_base.h),
// one that opens (getUserMedia, selectAudioInput) and one that lets go (the disposes, a
// connection's close), so that a close that stalls holds up no microphone opened after
// it. A dispose never overtakes the open it follows: it names what that open answered.
//
// A job never changes the plugin's maps: it posts what it made to the platform thread,
// which owns them. What a job holds of libwebrtc's is let go of here, never on the
// platform thread, where the last hold of a track, a stream or a connection waits for
// libwebrtc's signalling thread: a job keeps it (Keep) until the platform thread, done
// with it, gives it back (Release). The task the platform thread runs only borrows it,
// so a task that never runs (the plugin gone) lets go of nothing.
//
// As the plugin goes, before libwebrtc ends, Close takes no later job, drops the jobs
// not started (what they hold let go of here), waits for the one running to its end,
// with no limit (the process ends 10 s after a quit begins in any case), and lets go of
// everything kept. Nothing of libwebrtc's is used or let go of after Close returns.
//
// For tests only, FOGATA_TEST_STALL=<method>[,<method>...] holds the named jobs before
// their call until the file FOGATA_TEST_STALL_RELEASE names exists (looked for every
// 20 ms, with no deadline; released at once as the plugin goes): a stalled call as
// libwebrtc gives one, with every later job waiting behind it. Built only outside release
// builds: the plugin's release build defines FOGATA_NO_TEST_HOOKS (linux/ and windows/
// CMakeLists.txt), and there the variables are not read.
//
// Header only, with no libwebrtc, so that its test (test/audio_worker_test.cc) builds
// anywhere.

#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <thread>
#include <utility>

namespace flutter_webrtc_plugin {

class AudioWorker {
 public:
  using Job = std::function<void()>;

  // The test stall gate from the environment (none unless FOGATA_TEST_STALL is set).
  AudioWorker() {
#ifndef FOGATA_NO_TEST_HOOKS
    const std::string names = Environment("FOGATA_TEST_STALL");
    const std::string release = Environment("FOGATA_TEST_STALL_RELEASE");
    if (names.empty()) return;
    if (release.empty()) {
      std::fprintf(stderr,
                   "Fogata: FOGATA_TEST_STALL without FOGATA_TEST_STALL_RELEASE: "
                   "no call is held\n");
      return;
    }
    stall_release_ = release;
    const std::string& list = names;
    size_t start = 0;
    while (start <= list.size()) {
      size_t end = list.find(',', start);
      if (end == std::string::npos) end = list.size();
      if (end > start) stalled_.insert(list.substr(start, end - start));
      start = end + 1;
    }
#endif
  }

  ~AudioWorker() { Close(); }

  AudioWorker(const AudioWorker&) = delete;
  AudioWorker& operator=(const AudioWorker&) = delete;

  // Runs [job] on the worker once every job posted before it is done. [name] is the
  // plugin call's, for the test stall gate. False once Close began: [job] is then let
  // go of here, unrun. Posted from the platform thread (the jobs' order is the order
  // asked there); Release also posts from it.
  bool Post(const std::string& name, Job job) {
    std::unique_lock<std::mutex> guard(lock_);
    if (closing_) {
      guard.unlock();
      job = nullptr;
      return false;
    }
    if (!thread_.joinable()) {
      thread_ = std::thread([this] { Loop(); });
      worker_id_ = thread_.get_id();
    }
    queue_.push_back({name, std::move(job)});
    wake_.notify_all();
    return true;
  }

  // On the worker, from a job: keeps [held] until Release(token) or Close. The platform
  // thread may use it through a plain pointer meanwhile.
  template <typename Held>
  uint64_t Keep(std::shared_ptr<Held> held) {
    const uint64_t token = ++last_token_;
    kept_[token] = std::static_pointer_cast<void>(std::move(held));
    return token;
  }

  // Lets go of what Keep kept, on the worker, after the jobs posted before.
  void Release(uint64_t token) {
    Post(std::string(), [this, token] { kept_.erase(token); });
  }

  // Whether the caller runs on the worker.
  bool OnWorker() const {
    std::lock_guard<std::mutex> guard(lock_);
    return std::this_thread::get_id() == worker_id_;
  }

  // As the plugin goes, before libwebrtc ends, on the platform thread: see above.
  void Close() {
    std::unique_lock<std::mutex> guard(lock_);
    closing_ = true;
    wake_.notify_all();
    if (!thread_.joinable()) return;
    std::thread worker = std::move(thread_);
    guard.unlock();
    worker.join();
  }

 private:
  struct Queued {
    std::string name;
    Job job;
  };

  void Loop() {
    while (true) {
      Queued next;
      {
        std::unique_lock<std::mutex> guard(lock_);
        wake_.wait(guard, [this] { return closing_ || !queue_.empty(); });
        if (queue_.empty()) break;
        next = std::move(queue_.front());
        queue_.pop_front();
      }
      if (Hold(next.name)) next.job();
      // Let go of here, run or not: what it holds is libwebrtc's.
      next.job = nullptr;
    }
    kept_.clear();
  }

  // Whether the job may run: false once Close began, a held job included.
  bool Hold(const std::string& name) {
    std::unique_lock<std::mutex> guard(lock_);
    if (closing_) return false;
    if (stalled_.count(name) == 0) return true;
    bool told = false;
    while (!closing_) {
      // Looked for with the lock let go: Post and Close never wait for the disk.
      guard.unlock();
      const bool released = Exists(stall_release_);
      guard.lock();
      if (released) return !closing_;
      if (!told) {
        std::fprintf(stderr, "Fogata: %s held on the audio worker until %s exists\n",
                     name.c_str(), stall_release_.c_str());
        told = true;
      }
      // An interval to look again, not a limit.
      (void)wake_.wait_for(guard, std::chrono::milliseconds(20));
    }
    return false;
  }

 public:
  // Also for flutter_peerconnection.cc's signalling hold (FOGATA_TEST_HOLD_SIGNALLING).
  // MSVC refuses getenv and fopen (C4996, an error with /WX).
  static std::string Environment(const char* name) {
#ifdef _WIN32
    char* value = nullptr;
    size_t length = 0;
    if (_dupenv_s(&value, &length, name) != 0 || value == nullptr) return "";
    std::string result(value);
    free(value);
    return result;
#else
    const char* value = std::getenv(name);
    return value ? value : "";
#endif
  }

  static bool Exists(const std::string& path) {
    std::FILE* file = nullptr;
#ifdef _WIN32
    if (fopen_s(&file, path.c_str(), "r") != 0) file = nullptr;
#else
    file = std::fopen(path.c_str(), "r");
#endif
    if (file == nullptr) return false;
    std::fclose(file);
    return true;
  }

 private:
  mutable std::mutex lock_;
  std::condition_variable wake_;
  std::deque<Queued> queue_;
  std::thread thread_;
  std::thread::id worker_id_;  // kept once Close took thread_
  bool closing_ = false;
  std::set<std::string> stalled_;
  std::string stall_release_;
  // Only touched on the worker.
  std::map<uint64_t, std::shared_ptr<void>> kept_;
  uint64_t last_token_ = 0;
};

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_AUDIO_WORKER_H_
