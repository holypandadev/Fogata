#ifndef FOGATA_DEFERRED_RESULT_H_
#define FOGATA_DEFERRED_RESULT_H_

// Fogata: a method's answer taken off the thread that makes it and given later on the
// platform thread. The calls run off the platform thread (a sender's track changed, a
// connection's transceivers listed, its statistics read: FlutterWebRTC's sender and
// statistics workers) are the package's own, unchanged; each answers a DeferredResult,
// which hands what it was told (an Outcome, plain data, nothing of libwebrtc's) to
// [done] once, on whichever thread answered; [done] posts it to the platform thread,
// where Outcome::Give answers the real call.

#include <functional>
#include <memory>
#include <string>
#include <utility>

#include "flutter_common.h"

namespace flutter_webrtc_plugin {

struct Outcome {
  enum class Kind { kSuccess, kValue, kError, kNotImplemented };
  Kind kind = Kind::kSuccess;
  EncodableValue value;
  std::string code;
  std::string message;
  EncodableValue details;

  static Outcome Failure(const std::string& code, const std::string& message) {
    Outcome outcome;
    outcome.kind = Kind::kError;
    outcome.code = code;
    outcome.message = message;
    return outcome;
  }

  void Give(MethodResultProxy& result) const {
    switch (kind) {
      case Kind::kSuccess:
        result.Success();
        break;
      case Kind::kValue:
        result.Success(value);
        break;
      case Kind::kError:
        result.Error(code, message, details);
        break;
      case Kind::kNotImplemented:
        result.NotImplemented();
        break;
    }
  }
};

class DeferredResult : public MethodResultProxy {
 public:
  explicit DeferredResult(std::function<void(Outcome)> done)
      : done_(std::move(done)) {}

  void Success() override { Tell(Outcome()); }

  void Success(const EncodableValue& result) override {
    Outcome outcome;
    outcome.kind = Outcome::Kind::kValue;
    outcome.value = result;
    Tell(std::move(outcome));
  }

  void Error(const std::string& error_code, const std::string& error_message,
             const EncodableValue& error_details) override {
    Outcome outcome = Outcome::Failure(error_code, error_message);
    outcome.details = error_details;
    Tell(std::move(outcome));
  }

  void Error(const std::string& error_code,
             const std::string& error_message = "") override {
    Tell(Outcome::Failure(error_code, error_message));
  }

  void NotImplemented() override {
    Outcome outcome;
    outcome.kind = Outcome::Kind::kNotImplemented;
    Tell(std::move(outcome));
  }

 private:
  // Once: a call answers one time.
  void Tell(Outcome outcome) {
    std::function<void(Outcome)> done = std::move(done_);
    done_ = nullptr;
    if (done) done(std::move(outcome));
  }

  std::function<void(Outcome)> done_;
};

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_DEFERRED_RESULT_H_
