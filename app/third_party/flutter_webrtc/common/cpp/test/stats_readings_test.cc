// The statistics readings waiting for libwebrtc on Linux and Windows
// (fogata_stats_readings.h): one reading for a connection and track however many ask
// while it waits, at most four answers waiting for it and the rest told at once, a
// connection's close answering at once those waiting and those asked until it ends, a
// reading's late answer reaching nobody once they were told, and a later reading of the
// same connection after the close answered by its own reading. Plain C++, no libwebrtc.

#include <cstdio>
#include <string>
#include <vector>

#include "fogata_stats_readings.h"

using flutter_webrtc_plugin::StatsReadings;

namespace {

int failures = 0;

void check(bool ok, const std::string& what) {
  if (!ok) {
    std::printf("FAIL: %s\n", what.c_str());
    failures++;
  }
}

using Readings = StatsReadings<int>;
using Asked = Readings::Asked;

void Coalesced() {
  Readings readings;
  uint64_t first = 0;
  check(readings.Ask("a", "t", 1, &first) == Asked::kRead, "the first reading is asked");
  uint64_t unused = 0;
  check(readings.Ask("a", "t", 2, &unused) == Asked::kJoined, "the second waits for it");
  check(readings.Ask("a", "t", 3, &unused) == Asked::kJoined, "the third too");
  check(readings.Ask("a", "t", 4, &unused) == Asked::kJoined, "the fourth too");
  check(readings.Ask("a", "t", 5, &unused) == Asked::kBusy,
        "the fifth is told at once it is still being read");
  uint64_t other = 0;
  check(readings.Ask("a", "", 6, &other) == Asked::kRead,
        "the whole connection is a reading of its own");
  check(readings.Ask("b", "t", 7, &unused) == Asked::kRead,
        "another connection's is a reading of its own");
  check(readings.waiting() == 6, "six answers wait");
  const std::vector<int> answers = readings.Done(Readings::Key("a", "t"), first);
  check(answers == std::vector<int>({1, 2, 3, 4}), "the reading answers those waiting for it");
  check(readings.Done(Readings::Key("a", "t"), first).empty(), "once");
  check(readings.Ask("a", "t", 8, &unused) == Asked::kRead, "then a new reading is asked");
}

void Closing() {
  Readings readings;
  uint64_t a = 0;
  uint64_t b = 0;
  uint64_t unused = 0;
  readings.Ask("a", "t", 1, &a);
  readings.Ask("a", "t", 2, &unused);
  readings.Ask("a", "", 3, &unused);
  readings.Ask("b", "t", 4, &b);
  std::vector<int> told = readings.Closing("a");
  check(told.size() == 3, "a close answers at once every reading of its connection waiting");
  check(readings.IsClosing("a") && !readings.IsClosing("b"), "only that connection closes");
  check(readings.Ask("a", "t", 5, &unused) == Asked::kClosing,
        "a reading asked during the close is answered at once");
  check(readings.Ask("a", "t", 6, &unused) == Asked::kClosing,
        "however late in the close it is asked");
  check(readings.Done(Readings::Key("a", "t"), a).empty(),
        "the reading's late answer reaches nobody");
  check(readings.Done(Readings::Key("b", "t"), b) == std::vector<int>({4}),
        "another connection's readings are left to their own answer");
  readings.Closing("a");  // a second close of the same connection meanwhile
  readings.Closed("a");
  check(readings.IsClosing("a"), "closing until every close ended");
  readings.Closed("a");
  check(!readings.IsClosing("a"), "not once the closes ended");
  uint64_t again = 0;
  check(readings.Ask("a", "t", 7, &again) == Asked::kRead,
        "after the close, a reading is asked again");
  check(again != a, "under a number of its own");
  check(readings.Done(Readings::Key("a", "t"), a).empty(),
        "the old reading's answer never answers the new one");
  check(readings.Done(Readings::Key("a", "t"), again) == std::vector<int>({7}),
        "the new reading answers it");
  readings.Closed("never");
}

}  // namespace

int main() {
  Coalesced();
  Closing();
  if (failures != 0) {
    std::printf("stats_readings_test: %d failed\n", failures);
    return 1;
  }
  std::printf("stats_readings_test: all passed\n");
  return 0;
}
