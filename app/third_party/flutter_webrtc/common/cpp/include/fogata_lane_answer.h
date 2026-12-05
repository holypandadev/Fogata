#ifndef FOGATA_LANE_ANSWER_H_
#define FOGATA_LANE_ANSWER_H_

// Fogata: the answer of a connection's call made on the sender lane
// (FlutterWebRTC::OnConnectionLane). Some calls answer while the lane is still in them (a
// sender's track or parameters changed, a channel's direction, the transceivers listed);
// others answer later, from libwebrtc's signalling thread (an offer or answer made, a
// description set). The lane keeps the connection busy only while it is in the call
// (fogata_parked_calls.h): an answer told meanwhile goes with the lane's own step to the
// platform thread, which settles the connection, gives the answer and then runs the calls
// that waited, in that order, as when the call ran on the platform thread; an answer told
// after the lane left the call goes to the platform thread on its own.
//
// Any thread. Header only, with no libwebrtc, so that its test
// (test/connection_lane_test.cc) builds anywhere.

#include <mutex>
#include <utility>

namespace flutter_webrtc_plugin {

template <typename Outcome>
class LaneAnswer {
 public:
  // From the thread the call answers on. True: the lane is still in the call and keeps
  // [outcome] for its step to the platform thread. False: [outcome] is left to the caller,
  // to give on the platform thread itself.
  bool Told(Outcome& outcome) {
    std::lock_guard<std::mutex> guard(lock_);
    if (returned_) return false;
    kept_ = std::move(outcome);
    has_kept_ = true;
    return true;
  }

  // From the lane, once the call returned. True with [outcome] set when the call answered
  // meanwhile; any later answer goes on its own (Told answers false).
  bool Returned(Outcome* outcome) {
    std::lock_guard<std::mutex> guard(lock_);
    returned_ = true;
    if (!has_kept_) return false;
    *outcome = std::move(kept_);
    has_kept_ = false;
    return true;
  }

 private:
  std::mutex lock_;
  bool returned_ = false;
  bool has_kept_ = false;
  Outcome kept_;
};

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_LANE_ANSWER_H_
