#ifndef FOGATA_CONNECTION_LANE_H_
#define FOGATA_CONNECTION_LANE_H_

// Fogata: how a connection's calls run off the platform thread (Linux, Windows), the
// plugin's own steps written once, here, for FlutterWebRTC (OnConnectionLane, ReadStats)
// and FlutterPeerConnection (RTCPeerConnectionClose, RTCPeerConnectionDispose) and for
// their test (test/connection_lane_test.cc), which runs these same functions against a
// library of its own whose calls stall:
// - OnLane: a call on the sender lane, the connection busy (fogata_parked_calls.h) while
//   the lane is in it, its answer given as fogata_lane_answer.h says;
// - ReadOnStatsLane: a statistics reading on the statistics lane, its answers waiting as
//   fogata_stats_readings.h says;
// - CloseOnWorker: a connection closed on the release worker, the connection busy and
//   its readings answered at once that it is being closed until the close ends.
// What the worker borrows ([held]) is kept there and let go of there
// (fogata_audio_worker.h). [on_platform] runs a task on the platform thread while the
// plugin is there, borrowing what the worker keeps (FlutterWebRTCBase::OnPlatform);
// [post] does the same from any thread, maybe after the plugin went
// (FlutterWebRTCBase::PlatformPoster). The lanes, the waiting calls and the readings
// belong to the plugin, which closes the lanes before they go.
//
// Header only, with no libwebrtc, so that its test builds anywhere.

#include <cstdint>
#include <functional>
#include <memory>
#include <string>
#include <utility>
#include <vector>

#include "fogata_audio_worker.h"
#include "fogata_lane_answer.h"
#include "fogata_parked_calls.h"
#include "fogata_stats_readings.h"

namespace flutter_webrtc_plugin {

using PlatformTask = std::function<void(std::function<void()>)>;
using WaitingCalls = ParkedCalls<std::function<void()>>;

// Runs [call] on [lane] with [held], connection [key] busy until it returns. [call] tells
// its outcome through the function it is given, at once or later from any thread; [give]
// answers it on the platform thread.
template <typename Outcome, typename Held>
void OnLane(AudioWorker& lane,
            WaitingCalls& waiting,
            const std::string& name,
            const std::string& key,
            std::shared_ptr<Held> held,
            std::function<void(Held&, std::function<void(Outcome)>)> call,
            std::function<void(const Outcome&)> give,
            PlatformTask on_platform,
            PlatformTask post,
            std::function<void()> run_waiting) {
  waiting.Busy(key);
  AudioWorker* worker = &lane;
  WaitingCalls* calls = &waiting;
  lane.Post(name, [worker, calls, key, held = std::move(held), call = std::move(call), give,
                   on_platform, post, run_waiting]() {
    auto handoff = std::make_shared<LaneAnswer<Outcome>>();
    call(*held, [handoff, give, post](Outcome told) {
      if (handoff->Told(told)) return;
      post([give, told]() { give(told); });
    });
    auto outcome = std::make_shared<Outcome>();
    const bool answered = handoff->Returned(outcome.get());
    const uint64_t token = worker->Keep(held);
    on_platform([worker, calls, key, token, outcome, answered, give, run_waiting]() {
      calls->Settle(key);
      if (answered) give(*outcome);
      worker->Release(token);
      run_waiting();
    });
  });
}

// A reading of [connection] ([track]) with [answer]: joined to one under way, refused at
// once past StatsReadings::kMaxWaiting or while the connection is being closed ([refuse]
// with the reason), else [read] runs on [lane] with [held] and tells its outcome from any
// thread; [give] answers every reading waiting for it on the platform thread.
template <typename Outcome, typename Answer, typename Held>
void ReadOnStatsLane(StatsReadings<Answer>& readings,
                     AudioWorker& lane,
                     const std::string& connection,
                     const std::string& track,
                     Answer answer,
                     std::shared_ptr<Held> held,
                     std::function<void(Held&, std::function<void(Outcome)>)> read,
                     std::function<void(const Answer&, const Outcome&)> give,
                     std::function<void(const Answer&, const std::string&)> refuse,
                     PlatformTask post) {
  uint64_t reading = 0;
  switch (readings.Ask(connection, track, answer, &reading)) {
    case StatsReadings<Answer>::Asked::kJoined:
      return;
    case StatsReadings<Answer>::Asked::kBusy:
      refuse(answer, "the statistics are still being read");
      return;
    case StatsReadings<Answer>::Asked::kClosing:
      refuse(answer, "the connection is being closed");
      return;
    case StatsReadings<Answer>::Asked::kRead:
      break;
  }
  const std::string key = StatsReadings<Answer>::Key(connection, track);
  StatsReadings<Answer>* kept = &readings;
  auto told = [kept, post, key, reading, give](Outcome outcome) {
    post([kept, key, reading, give, outcome]() {
      for (auto& each : kept->Done(key, reading)) give(each, outcome);
    });
  };
  lane.Post("getStats", [held = std::move(held), read = std::move(read), told]() {
    read(*held, told);
  });
}

// Closes connection [connection] (waiting calls' key [key]) on [worker] with [close],
// which runs there with [held]; its readings waiting now are answered at once that it is
// being closed ([closing]), and those asked until it ends are refused by ReadOnStatsLane.
// Then [done] runs on the platform thread with [held] (it changes the maps and answers),
// before the connection is given back and the calls that waited run.
template <typename Answer, typename Held>
void CloseOnWorker(AudioWorker& worker,
                   WaitingCalls& waiting,
                   StatsReadings<Answer>& readings,
                   const std::string& name,
                   const std::string& connection,
                   const std::string& key,
                   std::shared_ptr<Held> held,
                   std::function<void(Held&)> close,
                   std::function<void(Held&)> done,
                   std::function<void(const Answer&)> closing,
                   PlatformTask on_platform,
                   std::function<void()> run_waiting) {
  waiting.Busy(key);
  for (auto& each : readings.Closing(connection)) closing(each);
  AudioWorker* lane = &worker;
  WaitingCalls* calls = &waiting;
  StatsReadings<Answer>* kept = &readings;
  worker.Post(name, [lane, calls, kept, connection, key, held = std::move(held),
                     close = std::move(close), done, on_platform, run_waiting]() {
    close(*held);
    Held* closed = held.get();
    const uint64_t token = lane->Keep(held);
    on_platform([lane, calls, kept, connection, key, closed, token, done, run_waiting]() {
      done(*closed);
      calls->Settle(key);
      kept->Closed(connection);
      lane->Release(token);
      run_waiting();
    });
  });
}

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_CONNECTION_LANE_H_
