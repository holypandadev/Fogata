#ifndef FOGATA_STATS_READINGS_H_
#define FOGATA_STATS_READINGS_H_

// Fogata: the statistics readings waiting for libwebrtc (Linux, Windows), as macOS keeps
// them (FlutterWebRTCPlugin.m, getStats). The application reads every connection's
// statistics every 600 ms; each reading waits in libwebrtc for its signalling thread,
// which another connection's close can hold for as long as it stalls. Readings are asked
// off the platform thread (FlutterWebRTCBase::stats_worker_), and here, on the platform
// thread, the answers wait:
// - a reading asked again while one of the same connection and track waits is answered
//   with that one; at most kMaxWaiting answers wait for one reading, the others are told
//   at once it is still being read, so a stall piles up no readings;
// - from the moment a connection's close starts until it ends, every reading of it is
//   answered at once that the connection is being closed: those already waiting as the
//   close starts (Closing gives them back), and those asked meanwhile (IsClosing), which
//   neither wait for the close nor for a reading that may never end.
// A reading's own answer, coming late after those were told, answers nobody.
//
// Only the platform thread uses it. Header only, with no libwebrtc, so that its test
// (test/stats_readings_test.cc) builds anywhere.

#include <cstddef>
#include <cstdint>
#include <map>
#include <string>
#include <utility>
#include <vector>

namespace flutter_webrtc_plugin {

template <typename Answer>
class StatsReadings {
 public:
  static constexpr size_t kMaxWaiting = 4;

  enum class Asked {
    kRead,     // a new reading: ask libwebrtc, then Done(key, reading)
    kJoined,   // waits for the reading under way
    kBusy,     // kMaxWaiting wait already: answer at once that it is still being read
    kClosing,  // the connection is being closed: answer at once
  };

  static std::string Key(const std::string& connection, const std::string& track) {
    // The unit separator appears in no id the plugin makes.
    return connection + '\x1f' + track;
  }

  // A reading of [connection] ([track]: empty for the whole connection) asked, with
  // [answer]; for kRead, [reading] is set to the number Done takes. [answer] is kept
  // for kRead and kJoined only.
  Asked Ask(const std::string& connection, const std::string& track, Answer answer,
            uint64_t* reading) {
    if (IsClosing(connection)) return Asked::kClosing;
    const std::string key = Key(connection, track);
    auto it = waiting_.find(key);
    if (it != waiting_.end()) {
      if (it->second.answers.size() >= kMaxWaiting) return Asked::kBusy;
      it->second.answers.push_back(std::move(answer));
      return Asked::kJoined;
    }
    Waiting& entry = waiting_[key];
    entry.connection = connection;
    entry.reading = ++last_reading_;
    entry.answers.push_back(std::move(answer));
    if (reading != nullptr) *reading = entry.reading;
    return Asked::kRead;
  }

  // Reading [reading] of [key] is done: the answers waiting for it, none if they were
  // told already (its connection's close started).
  std::vector<Answer> Done(const std::string& key, uint64_t reading) {
    std::vector<Answer> answers;
    auto it = waiting_.find(key);
    if (it == waiting_.end() || it->second.reading != reading) return answers;
    answers = std::move(it->second.answers);
    waiting_.erase(it);
    return answers;
  }

  // [connection]'s close starts: the answers waiting for its readings, to be told it is
  // being closed. Counted, as a close and a dispose may both be under way.
  std::vector<Answer> Closing(const std::string& connection) {
    closing_[connection]++;
    std::vector<Answer> answers;
    for (auto it = waiting_.begin(); it != waiting_.end();) {
      if (it->second.connection == connection) {
        for (auto& answer : it->second.answers) answers.push_back(std::move(answer));
        it = waiting_.erase(it);
      } else {
        ++it;
      }
    }
    return answers;
  }

  // [connection]'s close ended.
  void Closed(const std::string& connection) {
    auto it = closing_.find(connection);
    if (it == closing_.end()) return;
    if (--it->second <= 0) closing_.erase(it);
  }

  bool IsClosing(const std::string& connection) const {
    return closing_.count(connection) != 0;
  }

  // For tests: the answers waiting, in all.
  size_t waiting() const {
    size_t count = 0;
    for (const auto& entry : waiting_) count += entry.second.answers.size();
    return count;
  }

 private:
  struct Waiting {
    std::string connection;
    uint64_t reading = 0;
    std::vector<Answer> answers;
  };

  std::map<std::string, Waiting> waiting_;
  std::map<std::string, int> closing_;
  uint64_t last_reading_ = 0;
};

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_STATS_READINGS_H_
