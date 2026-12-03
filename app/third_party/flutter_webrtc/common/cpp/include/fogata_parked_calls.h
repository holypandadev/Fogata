#ifndef FOGATA_PARKED_CALLS_H_
#define FOGATA_PARKED_CALLS_H_

// Fogata: method calls that wait, on the platform thread, for what the audio worker has
// (fogata_audio_worker.h). While a stream is with it (an audio stream's or track's
// dispose) or a connection is (its close), that object is busy: the worker may change
// it, and libwebrtc's wrapper keeps a stream's track lists unguarded. A call naming a
// busy object (its streamId, streamIds or peerConnectionId) waits here, and so does
// every later call naming an object a waiting call names, so that calls about one
// object keep the order they were asked in, as when the platform thread did the work
// itself. Calls naming nothing busy go on at once: a mute among them. Each runs once the
// worker gave back all it names, from the task that gives them back.
//
// Only the platform thread uses it. Header only, with no libwebrtc, so that its test
// (test/audio_worker_test.cc) builds anywhere.

#include <deque>
#include <functional>
#include <map>
#include <set>
#include <string>
#include <utility>
#include <vector>

namespace flutter_webrtc_plugin {

template <typename Call>
class ParkedCalls {
 public:
  // [key] lent to the worker; counted, as two jobs may have it in turn.
  void Busy(const std::string& key) { busy_[key]++; }

  // [key] given back by one job.
  void Settle(const std::string& key) {
    auto it = busy_.find(key);
    if (it == busy_.end()) return;
    if (--it->second == 0) busy_.erase(it);
  }

  bool IsBusy(const std::string& key) const { return busy_.count(key) != 0; }

  // Whether a call naming [keys] must wait: one is busy or named by a waiting call.
  bool MustWait(const std::vector<std::string>& keys) const {
    for (const auto& key : keys) {
      if (IsBusy(key)) return true;
      for (const auto& parked : parked_) {
        for (const auto& named : parked.keys) {
          if (named == key) return true;
        }
      }
    }
    return false;
  }

  void Park(std::vector<std::string> keys, Call call) {
    parked_.push_back({std::move(keys), std::move(call)});
  }

  size_t waiting() const { return parked_.size(); }

  // Runs with [run], in the order they came, the waiting calls whose objects are all
  // free and named by no earlier call still waiting. [run] may lend objects again (a
  // dispose that waited), which keeps the calls after it waiting.
  void RunReady(const std::function<void(Call)>& run) {
    if (running_) return;
    running_ = true;
    while (true) {
      // Looked for from the start each time: the call run before may have lent an
      // object again, or parked one more.
      std::set<std::string> held_back;
      auto it = parked_.begin();
      for (; it != parked_.end(); ++it) {
        bool ready = true;
        for (const auto& key : it->keys) {
          if (IsBusy(key) || held_back.count(key) != 0) ready = false;
        }
        if (ready) break;
        held_back.insert(it->keys.begin(), it->keys.end());
      }
      if (it == parked_.end()) break;
      Call call = std::move(it->call);
      parked_.erase(it);
      run(std::move(call));
    }
    running_ = false;
  }

 private:
  struct Parked {
    std::vector<std::string> keys;
    Call call;
  };

  std::map<std::string, int> busy_;
  std::deque<Parked> parked_;
  bool running_ = false;
};

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_PARKED_CALLS_H_
