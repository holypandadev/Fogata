#include "flutter_peerconnection.h"

#include "flutter_utf8_sanitize.h"

#include "base/scoped_ref_ptr.h"
#include "flutter_data_channel.h"
#include "flutter_frame_capturer.h"
#include "fogata_connection_lane.h"
#include "rtc_dtmf_sender.h"
#include "rtc_rtp_parameters.h"

#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <mutex>
#include <optional>
// The worker thread for off-platform-thread track publish on Windows (see AddTrack), and
// the test signalling hold (HoldSignalling).
#include <thread>

namespace flutter_webrtc_plugin {

std::string RTCMediaTypeToString(RTCMediaType type) {
  switch (type) {
    case libwebrtc::RTCMediaType::AUDIO:
      return "audio";
    case libwebrtc::RTCMediaType::VIDEO:
      return "video";
    case libwebrtc::RTCMediaType::DATA:
      return "data";
    case libwebrtc::RTCMediaType::UNSUPPORTED:
      return "unsupported";
  }
  return "";
}

std::string transceiverDirectionString(RTCRtpTransceiverDirection direction) {
  switch (direction) {
    case RTCRtpTransceiverDirection::kSendRecv:
      return "sendrecv";
    case RTCRtpTransceiverDirection::kSendOnly:
      return "sendonly";
    case RTCRtpTransceiverDirection::kRecvOnly:
      return "recvonly";
    case RTCRtpTransceiverDirection::kInactive:
      return "inactive";
    case RTCRtpTransceiverDirection::kStopped:
      return "stoped";
  }
  return "";
}

const char* iceConnectionStateString(RTCIceConnectionState state) {
  switch (state) {
    case RTCIceConnectionStateNew:
      return "new";
    case RTCIceConnectionStateChecking:
      return "checking";
    case RTCIceConnectionStateConnected:
      return "connected";
    case RTCIceConnectionStateCompleted:
      return "completed";
    case RTCIceConnectionStateFailed:
      return "failed";
    case RTCIceConnectionStateDisconnected:
      return "disconnected";
    case RTCIceConnectionStateClosed:
      return "closed";
    case RTCIceConnectionStateMax:
      return "statemax";
  }
  return "";
}

const char* signalingStateString(RTCSignalingState state) {
  switch (state) {
    case RTCSignalingStateStable:
      return "stable";
    case RTCSignalingStateHaveLocalOffer:
      return "have-local-offer";
    case RTCSignalingStateHaveLocalPrAnswer:
      return "have-local-pranswer";
    case RTCSignalingStateHaveRemoteOffer:
      return "have-remote-offer";
    case RTCSignalingStateHaveRemotePrAnswer:
      return "have-remote-pranswer";
    case RTCSignalingStateClosed:
      return "closed";
  }
  return "";
}

const char* peerConnectionStateString(RTCPeerConnectionState state) {
  switch (state) {
    case RTCPeerConnectionStateNew:
      return "new";
    case RTCPeerConnectionStateConnecting:
      return "connecting";
    case RTCPeerConnectionStateConnected:
      return "connected";
    case RTCPeerConnectionStateDisconnected:
      return "disconnected";
    case RTCPeerConnectionStateFailed:
      return "failed";
    case RTCPeerConnectionStateClosed:
      return "closed";
  }
  return "";
}

const char* iceGatheringStateString(RTCIceGatheringState state) {
  switch (state) {
    case RTCIceGatheringStateNew:
      return "new";
    case RTCIceGatheringStateGathering:
      return "gathering";
    case RTCIceGatheringStateComplete:
      return "complete";
  }
  return "";
}

double stringToBitratePriority(const std::string& priority) {
  if (priority == "very-low") return 0.5;
  if (priority == "low") return 1.0;
  if (priority == "medium") return 2.0;
  if (priority == "high") return 4.0;
  return 1.0;
}

std::string bitratePriorityToString(double bitratePriority) {
  if (bitratePriority <= 0.5) return "very-low";
  if (bitratePriority <= 1.0) return "low";
  if (bitratePriority <= 2.0) return "medium";
  return "high";
}

libwebrtc::RTCPriority stringToRTCPriority(const std::string& priority) {
  if (priority == "very-low") return libwebrtc::RTCPriority::kVeryLow;
  if (priority == "low") return libwebrtc::RTCPriority::kLow;
  if (priority == "medium") return libwebrtc::RTCPriority::kMedium;
  if (priority == "high") return libwebrtc::RTCPriority::kHigh;
  return libwebrtc::RTCPriority::kLow;
}

std::string rtcPriorityToString(libwebrtc::RTCPriority priority) {
  switch (priority) {
    case libwebrtc::RTCPriority::kVeryLow: return "very-low";
    case libwebrtc::RTCPriority::kLow: return "low";
    case libwebrtc::RTCPriority::kMedium: return "medium";
    case libwebrtc::RTCPriority::kHigh: return "high";
  }
  return "low";
}

EncodableMap rtpParametersToMap(
    libwebrtc::scoped_refptr<libwebrtc::RTCRtpParameters> rtpParameters) {
  EncodableMap info;
  info[EncodableValue("transactionId")] =
      EncodableValue(rtpParameters->transaction_id().std_string());

  EncodableMap rtcp;
  rtcp[EncodableValue("cname")] =
      EncodableValue(rtpParameters->rtcp_parameters()->cname().std_string());
  rtcp[EncodableValue("reducedSize")] =
      EncodableValue(rtpParameters->rtcp_parameters()->reduced_size());

  info[EncodableValue("rtcp")] = EncodableValue((rtcp));

  EncodableList headerExtensions;
  auto header_extensions = rtpParameters->header_extensions();
  for (scoped_refptr<libwebrtc::RTCRtpExtension> extension :
       header_extensions.std_vector()) {
    EncodableMap map;
    map[EncodableValue("uri")] = EncodableValue(extension->uri().std_string());
    map[EncodableValue("id")] = EncodableValue(extension->id());
    map[EncodableValue("encrypted")] = EncodableValue(extension->encrypt());
    headerExtensions.push_back(EncodableValue(map));
  }
  info[EncodableValue("headerExtensions")] = EncodableValue(headerExtensions);

  EncodableList encodings_info;
  auto encodings = rtpParameters->encodings();
  for (scoped_refptr<libwebrtc::RTCRtpEncodingParameters> encoding :
       encodings.std_vector()) {
    EncodableMap map;
    map[EncodableValue("active")] = EncodableValue(encoding->active());
    map[EncodableValue("maxBitrate")] =
        EncodableValue(encoding->max_bitrate_bps());
    map[EncodableValue("minBitrate")] =
        EncodableValue(encoding->min_bitrate_bps());
    map[EncodableValue("maxFramerate")] =
        EncodableValue(static_cast<int>(encoding->max_framerate()));
    map[EncodableValue("scaleResolutionDownBy")] =
        EncodableValue(encoding->scale_resolution_down_by());
    map[EncodableValue("scalabilityMode")] =
        EncodableValue(encoding->scalability_mode().std_string());
    map[EncodableValue("ssrc")] =
        EncodableValue(static_cast<int>(encoding->ssrc()));
    map[EncodableValue("priority")] =
        EncodableValue(bitratePriorityToString(encoding->bitrate_priority()));
    map[EncodableValue("networkPriority")] =
        EncodableValue(rtcPriorityToString(encoding->network_priority()));
    encodings_info.push_back(EncodableValue(map));
  }
  info[EncodableValue("encodings")] = EncodableValue(encodings_info);

  EncodableList codecs_info;
  auto codecs = rtpParameters->codecs();
  for (scoped_refptr<RTCRtpCodecParameters> codec : codecs.std_vector()) {
    EncodableMap map;
    map[EncodableValue("name")] = EncodableValue(codec->name().std_string());
    map[EncodableValue("payloadType")] = EncodableValue(codec->payload_type());
    map[EncodableValue("clockRate")] = EncodableValue(codec->clock_rate());
    map[EncodableValue("numChannels")] = EncodableValue(codec->num_channels());

    EncodableMap param;
    auto parameters = codec->parameters();
    for (auto item : parameters.std_vector()) {
      param[EncodableValue(item.first.std_string())] =
          EncodableValue(item.second.std_string());
    }
    map[EncodableValue("parameters")] = EncodableValue(param);

    map[EncodableValue("kind")] =
        EncodableValue(RTCMediaTypeToString(codec->kind()));

    codecs_info.push_back(EncodableValue(map));
  }
  info[EncodableValue("codecs")] = EncodableValue(codecs_info);

  switch (rtpParameters->GetDegradationPreference()) {
    case libwebrtc::RTCDegradationPreference::MAINTAIN_FRAMERATE:
      info[EncodableValue("degradationPreference")] =
          EncodableValue("maintain-framerate");
      break;
    case libwebrtc::RTCDegradationPreference::MAINTAIN_RESOLUTION:
      info[EncodableValue("degradationPreference")] =
          EncodableValue("maintain-resolution");
      break;
    case libwebrtc::RTCDegradationPreference::BALANCED:
      info[EncodableValue("degradationPreference")] =
          EncodableValue("balanced");
      break;
    case libwebrtc::RTCDegradationPreference::MAINTAIN_FRAMERATE_AND_RESOLUTION:
      info[EncodableValue("degradationPreference")] =
          EncodableValue("maintain-framerate-and-resolution");
      break;
    default:
      info[EncodableValue("degradationPreference")] =
          EncodableValue("balanced");
      break;
  }

  return info;
}

EncodableMap dtmfSenderToMap(scoped_refptr<RTCDtmfSender> dtmfSender,
                             std::string id) {
  EncodableMap info;
  if (nullptr != dtmfSender.get()) {
    info[EncodableValue("dtmfSenderId")] = EncodableValue(id);
    if (dtmfSender.get()) {
      info[EncodableValue("interToneGap")] =
          EncodableValue(dtmfSender->inter_tone_gap());
      info[EncodableValue("duration")] = EncodableValue(dtmfSender->duration());
    }
  }
  return info;
}

EncodableMap mediaTrackToMap(
    libwebrtc::scoped_refptr<libwebrtc::RTCMediaTrack> track) {
  EncodableMap info;
  if (nullptr == track.get()) {
    return info;
  }
  info[EncodableValue("id")] = EncodableValue(track->id().std_string());
  info[EncodableValue("kind")] = EncodableValue(track->kind().std_string());
  std::string kind = track->kind().std_string();
  if (0 == kind.compare("video")) {
    info[EncodableValue("readyState")] =
        EncodableValue(static_cast<RTCVideoTrack*>(track.get())->state());
    info[EncodableValue("label")] = EncodableValue("video");
  } else if (0 == kind.compare("audio")) {
    info[EncodableValue("readyState")] =
        EncodableValue(static_cast<RTCAudioTrack*>(track.get())->state());
    info[EncodableValue("label")] = EncodableValue("audio");
  }
  info[EncodableValue("enabled")] = EncodableValue(track->enabled());

  return info;
}

EncodableMap rtpSenderToMap(
    libwebrtc::scoped_refptr<libwebrtc::RTCRtpSender> sender) {
  EncodableMap info;
  std::string id = sender->id().std_string();
  info[EncodableValue("senderId")] = EncodableValue(id);
  info[EncodableValue("ownsTrack")] = EncodableValue(true);
  info[EncodableValue("dtmfSender")] =
      EncodableValue(dtmfSenderToMap(sender->dtmf_sender(), id));
  info[EncodableValue("rtpParameters")] =
      EncodableValue(rtpParametersToMap(sender->parameters()));
  info[EncodableValue("track")] =
      EncodableValue(mediaTrackToMap(sender->track()));
  return info;
}

std::string trackStateToString(libwebrtc::RTCMediaTrack::RTCTrackState state) {
  switch (state) {
    case libwebrtc::RTCMediaTrack::kLive:
      return "live";
    case libwebrtc::RTCMediaTrack::kEnded:
      return "ended";
    default:
      return "";
  }
}

EncodableMap rtpReceiverToMap(
    libwebrtc::scoped_refptr<libwebrtc::RTCRtpReceiver> receiver) {
  EncodableMap info;
  info[EncodableValue("receiverId")] =
      EncodableValue(receiver->id().std_string());
  info[EncodableValue("rtpParameters")] =
      EncodableValue(rtpParametersToMap(receiver->parameters()));
  info[EncodableValue("track")] =
      EncodableValue(mediaTrackToMap(receiver->track()));
  return info;
}

EncodableMap transceiverToMap(scoped_refptr<RTCRtpTransceiver> transceiver) {
  EncodableMap info;
  info[EncodableValue("transceiverId")] =
      EncodableValue(transceiver->transceiver_id().std_string());
  info[EncodableValue("mid")] = EncodableValue(transceiver->mid().std_string());
  info[EncodableValue("direction")] =
      EncodableValue(transceiverDirectionString(transceiver->direction()));
  info[EncodableValue("sender")] =
      EncodableValue(rtpSenderToMap(transceiver->sender()));
  info[EncodableValue("receiver")] =
      EncodableValue(rtpReceiverToMap(transceiver->receiver()));
  return info;
}

EncodableMap mediaStreamToMap(scoped_refptr<RTCMediaStream> stream,
                              std::string id) {
  EncodableMap params;
  params[EncodableValue("streamId")] =
      EncodableValue(stream->id().std_string());
  params[EncodableValue("ownerTag")] = EncodableValue(id);
  EncodableList audioTracks;
  auto audio_tracks = stream->audio_tracks();
  for (scoped_refptr<RTCAudioTrack> val : audio_tracks.std_vector()) {
    audioTracks.push_back(EncodableValue(mediaTrackToMap(val)));
  }
  params[EncodableValue("audioTracks")] = EncodableValue(audioTracks);

  EncodableList videoTracks;
  auto video_tracks = stream->video_tracks();
  for (scoped_refptr<RTCVideoTrack> val : video_tracks.std_vector()) {
    videoTracks.push_back(EncodableValue(mediaTrackToMap(val)));
  }
  params[EncodableValue("videoTracks")] = EncodableValue(videoTracks);
  return params;
}

void FlutterPeerConnection::CreateRTCPeerConnection(
    const EncodableMap& configurationMap,
    const EncodableMap& constraintsMap,
    std::unique_ptr<MethodResultProxy> result) {
  // std::cout << " configuration = " << configurationMap.StringValue() <<
  // std::endl;
  // Fogata: each connection from its own configuration. Parsed over the last one's,
  // whatever this one leaves out was the last one's: after a call (its media bridge as
  // relay-only TURN server), the microphone test's loop, which names no ICE server, kept
  // that server and policy and never connected, so it never recorded or measured.
  base_->configuration_ = RTCConfiguration();
  base_->ParseRTCConfiguration(configurationMap, base_->configuration_);
  // std::cout << " constraints = " << constraintsMap.StringValue() <<
  // std::endl;
  scoped_refptr<RTCMediaConstraints> constraints =
      base_->ParseMediaConstraints(constraintsMap);

  // Fogata: made on connect_worker_, not on the platform thread: libwebrtc's factory
  // makes the connection on its signalling thread (a blocking call), which another
  // connection's close can hold, and every first offer or answer, a voice connected anew
  // and a call's start make one. The configuration and constraints are read here; the
  // factory's list is changed under factory_lock_ (Delete runs on the release worker).
  // The connection is listed, its observer made and the answer given on the platform
  // thread; the worker keeps its hold until then. Nothing can name it before: its id is
  // the answer.
  struct Making {
    RTCConfiguration configuration;
    scoped_refptr<RTCMediaConstraints> constraints;
    scoped_refptr<RTCPeerConnection> pc;
  };
  auto making = std::make_shared<Making>();
  making->configuration = base_->configuration_;
  making->constraints = constraints;
  std::string uuid = base_->GenerateUUID();
  std::shared_ptr<MethodResultProxy> answer(std::move(result));
  FlutterWebRTCBase* base = base_;
  base->connect_worker_.Post("createPeerConnection", [base, making, uuid, answer]() {
    {
      std::lock_guard<std::mutex> guard(base->factory_lock_);
      making->pc = base->factory_->Create(making->configuration, making->constraints);
    }
    // Fogata: the voice engine this connection started stays when it is freed, and with
    // it the list of microphones and speakers.
    if (making->pc.get() != nullptr) base->KeepVoiceEngine();
    Making* made = making.get();
    const uint64_t token = base->connect_worker_.Keep(making);
    base->OnPlatform([base, made, token, uuid, answer]() {
      if (made->pc.get() == nullptr) {
        answer->Error("createPeerConnectionFailed", "the connection could not be made");
        base->connect_worker_.Release(token);
        return;
      }
      base->peerconnections_[uuid] = made->pc;
      std::string id = uuid;
      std::string event_channel = "FlutterWebRTC/peerConnectionEvent" + id;
      std::unique_ptr<FlutterPeerConnectionObserver> observer(
          new FlutterPeerConnectionObserver(base, made->pc, base->messenger_,
                                            base->task_runner_, event_channel, id));
      base->peerconnection_observers_[uuid] = std::move(observer);
      EncodableMap params;
      params[EncodableValue("peerConnectionId")] = EncodableValue(uuid);
      answer->Success(EncodableValue(params));
      base->connect_worker_.Release(token);
    });
  });
}

// Fogata, for tests only: FOGATA_TEST_HOLD_SIGNALLING=<file> makes a connection's close
// (peerConnectionClose's and the dispose's, on the release worker) first hold libwebrtc's
// own signalling thread until <file> exists: an offer of that connection is asked, and its
// answer, which libwebrtc gives on its signalling thread, waits there. Every call that
// waits on that thread waits with it (a connection made, a channel added, a sender's
// parameters), as when a close stalls in WebRTC, which FOGATA_TEST_STALL (the plugin's own
// jobs only) does not show. The close goes on once the hold has begun (5 s at most), and
// itself waits for it to end. A connection closed already (a dispose after its close)
// answers the offer at once on the asking thread: nothing is held then, the release
// worker never. Not built into the plugin's release build (FOGATA_NO_TEST_HOOKS).
static void HoldSignalling(const scoped_refptr<RTCPeerConnection>& pc) {
#ifdef FOGATA_NO_TEST_HOOKS
  (void)pc;
#else
  const std::string release = AudioWorker::Environment("FOGATA_TEST_HOLD_SIGNALLING");
  if (release.empty() || AudioWorker::Exists(release)) return;
  const std::thread::id asking = std::this_thread::get_id();
  struct Begun {
    std::mutex lock;
    std::condition_variable told;
    bool begun = false;
  };
  auto begun = std::make_shared<Begun>();
  auto hold = [begun, release, asking]() {
    {
      std::lock_guard<std::mutex> guard(begun->lock);
      begun->begun = true;
    }
    begun->told.notify_all();
    if (std::this_thread::get_id() == asking) return;
    std::fprintf(stderr, "Fogata: libwebrtc's signalling thread held until %s exists\n",
                 release.c_str());
    while (!AudioWorker::Exists(release)) {
      std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
  };
  pc->CreateOffer([hold](const libwebrtc::string, const libwebrtc::string) { hold(); },
                  [hold](const char*) { hold(); }, RTCMediaConstraints::Create());
  std::unique_lock<std::mutex> guard(begun->lock);
  (void)begun->told.wait_for(guard, std::chrono::seconds(5), [&] { return begun->begun; });
#endif
}

void FlutterPeerConnection::RTCPeerConnectionClose(
    RTCPeerConnection* pc,
    const std::string& uuid,
    std::unique_ptr<MethodResultProxy> result) {
  auto it2 = base_->peerconnections_.find(uuid);
  if (it2 == base_->peerconnections_.end()) {
    result->Success();
    return;
  }
  // Fogata: closed on the release worker (fogata_audio_worker.h), in turn with the
  // microphone's disposes: libwebrtc's close waits for its signalling thread, which waits
  // for its worker and network threads, where the audio device is driven. The
  // connection stays listed until it is closed, and the calls naming it wait meanwhile
  // (fogata_parked_calls.h), its dispose among them; the worker keeps its hold until the
  // platform thread is done with it. The wrapper's close tells the observer of the
  // streams it received (OnRemoveStream) from the worker: that only sends an event,
  // which the event channel takes from any thread.
  struct Closing {
    scoped_refptr<RTCPeerConnection> pc;
  };
  auto closing = std::make_shared<Closing>();
  closing->pc = it2->second;
  std::shared_ptr<MethodResultProxy> answer(std::move(result));
  FlutterWebRTCBase* base = base_;
  // Fogata: until the close ends, its statistics readings are answered at once, those
  // waiting now too (fogata_stats_readings.h): none waits for a close that stalls.
  CloseOnWorker<std::shared_ptr<MethodResultProxy>, Closing>(
      base->release_worker_, base->parked_calls_, base->stats_readings_,
      "peerConnectionClose", uuid, FlutterWebRTCBase::ConnectionKey(uuid),
      std::move(closing),
      [](Closing& held) {
        HoldSignalling(held.pc);
        held.pc->Close();
      },
      [base, uuid, answer](Closing& held) {
        auto entry = base->peerconnections_.find(uuid);
        if (entry != base->peerconnections_.end() &&
            entry->second.get() == held.pc.get()) {
          base->peerconnections_.erase(entry);
        }
        answer->Success();
      },
      [](const std::shared_ptr<MethodResultProxy>& waiting) {
        waiting->Error("getStatsFailed", "the connection is being closed");
      },
      [base](std::function<void()> task) { base->OnPlatform(std::move(task)); },
      [base]() { base->RunParkedCalls(); });
}

void FlutterPeerConnection::RTCPeerConnectionDispose(
    RTCPeerConnection* pc,
    const std::string& uuid,
    std::unique_ptr<MethodResultProxy> result) {
  auto it = base_->peerconnection_observers_.find(uuid);
  if (it == base_->peerconnection_observers_.end()) {
    // Leave the connection map entry for a subsequent peerConnectionClose call.
    result->Success();
    return;
  }
  // Fogata: closed on the release worker, as peerConnectionClose closes it: a dispose
  // with no close before it, or one asked while another connection's close stalls,
  // waits there, not on the platform thread. Close() can still deliver OnRemoveStream
  // callbacks: the observer stays until the close ends, detached from the connection
  // there, and goes on the platform thread afterwards (the connection is closed by
  // then, so letting go of it waits for nothing); the factory's entry goes on the worker,
  // under factory_lock_. The calls naming the connection wait meanwhile
  // (fogata_parked_calls.h), and its statistics readings are answered at once
  // (fogata_stats_readings.h).
  struct Disposing {
    scoped_refptr<RTCPeerConnection> pc;
  };
  auto disposing = std::make_shared<Disposing>();
  disposing->pc = pc;
  FlutterPeerConnectionObserver* observer = it->second.get();
  std::shared_ptr<MethodResultProxy> answer(std::move(result));
  FlutterWebRTCBase* base = base_;
  CloseOnWorker<std::shared_ptr<MethodResultProxy>, Disposing>(
      base->release_worker_, base->parked_calls_, base->stats_readings_,
      "peerConnectionDispose", uuid, FlutterWebRTCBase::ConnectionKey(uuid),
      std::move(disposing),
      [base](Disposing& held) {
        HoldSignalling(held.pc);
        held.pc->Close();
        held.pc->DeRegisterRTCPeerConnectionObserver();
        // Fogata: the factory lists every connection it made, until told to forget one;
        // under factory_lock_, as a connection may be being made meanwhile.
        std::lock_guard<std::mutex> guard(base->factory_lock_);
        base->factory_->Delete(held.pc);
      },
      [base, uuid, observer, answer](Disposing&) {
        auto entry = base->peerconnection_observers_.find(uuid);
        if (entry != base->peerconnection_observers_.end() &&
            entry->second.get() == observer) {
          base->peerconnection_observers_.erase(entry);
        }
        // The connection map entry stays for a subsequent peerConnectionClose call.
        answer->Success();
      },
      [](const std::shared_ptr<MethodResultProxy>& waiting) {
        waiting->Error("getStatsFailed", "the connection is being closed");
      },
      [base](std::function<void()> task) { base->OnPlatform(std::move(task)); },
      [base]() { base->RunParkedCalls(); });
}

void FlutterPeerConnection::CreateOffer(
    const EncodableMap& constraintsMap,
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  scoped_refptr<RTCMediaConstraints> constraints =
      base_->ParseMediaConstraints(constraintsMap);
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  pc->CreateOffer(
      [result_ptr](const libwebrtc::string sdp, const libwebrtc::string type) {
        EncodableMap params;
        params[EncodableValue("sdp")] = EncodableValue(sdp.std_string());
        params[EncodableValue("type")] = EncodableValue(type.std_string());
        result_ptr->Success(EncodableValue(params));
      },
      [result_ptr](const char* error) {
        result_ptr->Error("createOfferFailed", error);
      },
      constraints);
}

void FlutterPeerConnection::CreateAnswer(
    const EncodableMap& constraintsMap,
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  scoped_refptr<RTCMediaConstraints> constraints =
      base_->ParseMediaConstraints(constraintsMap);
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  pc->CreateAnswer(
      [result_ptr](const libwebrtc::string sdp, const libwebrtc::string type) {
        EncodableMap params;
        params[EncodableValue("sdp")] = EncodableValue(sdp.std_string());
        params[EncodableValue("type")] = EncodableValue(type.std_string());
        result_ptr->Success(EncodableValue(params));
      },
      [result_ptr](const char* error) {
        result_ptr->Error("createAnswerFailed", error);
      },
      constraints);
}

void FlutterPeerConnection::SetLocalDescription(
    RTCSessionDescription* sdp,
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  pc->SetLocalDescription(
      sdp->sdp(), sdp->type(), [result_ptr]() { result_ptr->Success(); },
      [result_ptr](const char* error) {
        result_ptr->Error("setLocalDescriptionFailed", error);
      });
}

void FlutterPeerConnection::SetRemoteDescription(
    RTCSessionDescription* sdp,
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  pc->SetRemoteDescription(
      sdp->sdp(), sdp->type(), [result_ptr]() { result_ptr->Success(); },
      [result_ptr](const char* error) {
        result_ptr->Error("setRemoteDescriptionFailed", error);
      });
}

void FlutterPeerConnection::GetLocalDescription(
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  pc->GetLocalDescription(
      [result_ptr](const char* sdp, const char* type) {
        EncodableMap params;
        params[EncodableValue("sdp")] = sdp;
        params[EncodableValue("type")] = type;
        result_ptr->Success(EncodableValue(params));
      },
      [result_ptr](const char* error) {
        result_ptr->Error("getLocalDescriptionFailed", error);
      });
}

void FlutterPeerConnection::GetRemoteDescription(
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  pc->GetRemoteDescription(
      [result_ptr](const char* sdp, const char* type) {
        EncodableMap params;
        params[EncodableValue("sdp")] = sdp;
        params[EncodableValue("type")] = type;
        result_ptr->Success(EncodableValue(params));
      },
      [result_ptr](const char* error) {
        result_ptr->Error("getRemoteDescriptionFailed", error);
      });
}

scoped_refptr<RTCRtpTransceiverInit>
FlutterPeerConnection::mapToRtpTransceiverInit(const EncodableMap& params) {
  EncodableList streamIds = findList(params, "streamIds");

  std::vector<string> stream_ids;
  for (auto item : streamIds) {
    std::string id = GetValue<std::string>(item);
    stream_ids.push_back(id.c_str());
  }
  RTCRtpTransceiverDirection dir = RTCRtpTransceiverDirection::kInactive;
  EncodableValue direction = findEncodableValue(params, "direction");
  if (!direction.IsNull()) {
    dir = stringToTransceiverDirection(GetValue<std::string>(direction));
  }
  EncodableList sendEncodings = findList(params, "sendEncodings");
  std::vector<scoped_refptr<RTCRtpEncodingParameters>> encodings;
  for (EncodableValue value : sendEncodings) {
    encodings.push_back(mapToEncoding(GetValue<EncodableMap>(value)));
  }
  scoped_refptr<RTCRtpTransceiverInit> init =
      RTCRtpTransceiverInit::Create(dir, stream_ids, encodings);
  return init;
}

RTCRtpTransceiverDirection FlutterPeerConnection::stringToTransceiverDirection(
    std::string direction) {
  if (0 == direction.compare("sendrecv")) {
    return RTCRtpTransceiverDirection::kSendRecv;
  } else if (0 == direction.compare("sendonly")) {
    return RTCRtpTransceiverDirection::kSendOnly;
  } else if (0 == direction.compare("recvonly")) {
    return RTCRtpTransceiverDirection::kRecvOnly;
  } else if (0 == direction.compare("stoped")) {
    return RTCRtpTransceiverDirection::kStopped;
  } else if (0 == direction.compare("inactive")) {
    return RTCRtpTransceiverDirection::kInactive;
  }
  return RTCRtpTransceiverDirection::kInactive;
}

libwebrtc::scoped_refptr<libwebrtc::RTCRtpEncodingParameters>
FlutterPeerConnection::mapToEncoding(const EncodableMap& params) {
  libwebrtc::scoped_refptr<libwebrtc::RTCRtpEncodingParameters> encoding =
      RTCRtpEncodingParameters::Create();

  encoding->set_active(true);
  encoding->set_scale_resolution_down_by(1.0);
  encoding->set_bitrate_priority(1.0);
  encoding->set_network_priority(libwebrtc::RTCPriority::kLow);

  EncodableValue value = findEncodableValue(params, "active");
  if (!value.IsNull()) {
    encoding->set_active(GetValue<bool>(value));
  }

  value = findEncodableValue(params, "rid");
  if (!value.IsNull()) {
    const std::string rid = GetValue<std::string>(value);
    encoding->set_rid(rid.c_str());
  }

  value = findEncodableValue(params, "ssrc");
  if (!value.IsNull()) {
    encoding->set_ssrc((uint32_t)GetValue<int>(value));
  }

  value = findEncodableValue(params, "minBitrate");
  if (!value.IsNull()) {
    encoding->set_min_bitrate_bps(GetValue<int>(value));
  }

  value = findEncodableValue(params, "maxBitrate");
  if (!value.IsNull()) {
    encoding->set_max_bitrate_bps(GetValue<int>(value));
  }

  value = findEncodableValue(params, "maxFramerate");
  if (!value.IsNull()) {
    encoding->set_max_framerate(GetValue<int>(value));
  }

  value = findEncodableValue(params, "numTemporalLayers");
  if (!value.IsNull()) {
    encoding->set_num_temporal_layers(GetValue<int>(value));
  }

  value = findEncodableValue(params, "scaleResolutionDownBy");
  if (!value.IsNull()) {
    encoding->set_scale_resolution_down_by(GetValue<double>(value));
  }

  value = findEncodableValue(params, "scalabilityMode");
  if (!value.IsNull()) {
    encoding->set_scalability_mode(GetValue<std::string>(value));
  }

  value = findEncodableValue(params, "priority");
  if (!value.IsNull()) {
    encoding->set_bitrate_priority(stringToBitratePriority(GetValue<std::string>(value)));
  }

  value = findEncodableValue(params, "networkPriority");
  if (!value.IsNull()) {
    encoding->set_network_priority(stringToRTCPriority(GetValue<std::string>(value)));
  }

  return encoding;
}

RTCMediaType stringToMediaType(const std::string& mediaType) {
  RTCMediaType type = RTCMediaType::UNSUPPORTED;
  if (mediaType == "audio")
    type = RTCMediaType::AUDIO;
  else if (mediaType == "video")
    type = RTCMediaType::VIDEO;
  else if (mediaType == "data")
    type = RTCMediaType::DATA;
  return type;
}

void FlutterPeerConnection::AddTransceiver(
    RTCPeerConnection* pc,
    RTCMediaTrack* track,
    RTCMediaType type,
    scoped_refptr<RTCRtpTransceiverInit> init,
    std::unique_ptr<MethodResultProxy> result) {
  // Fogata: called on the sender lane (FlutterWebRTC::OnConnectionLane), never on the
  // platform thread: pc->AddTransceiver() is a proxy that blocks its caller until the
  // signalling thread finishes it, which another connection's close can hold, and the
  // first audio transceiver also makes the voice's sender, encoder and audio processing
  // there (about 600 ms on Windows, which froze the window as a call began). The
  // transceiver is let go of on the lane, the answer given on the platform thread.
  scoped_refptr<RTCRtpTransceiver> transceiver;
  if (init.get() != nullptr) {
    transceiver = track != nullptr ? pc->AddTransceiver(track, init)
                                   : pc->AddTransceiver(type, init);
  } else {
    transceiver = track != nullptr ? pc->AddTransceiver(track) : pc->AddTransceiver(type);
  }
  if (transceiver.get() != nullptr) {
    result->Success(EncodableValue(transceiverToMap(transceiver)));
  } else if (init.get() != nullptr) {
    result->Error("AddTransceiver(track | mediaType, init)", "AddTransceiver error");
  } else {
    result->Error("AddTransceiver(track, mediaType)", "AddTransceiver error");
  }
}

void FlutterPeerConnection::GetTransceivers(
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  EncodableMap map;
  EncodableList info;
  auto transceivers = pc->transceivers();
  for (scoped_refptr<RTCRtpTransceiver> transceiver :
       transceivers.std_vector()) {
    info.push_back(EncodableValue(transceiverToMap(transceiver)));
  }
  map[EncodableValue("transceivers")] = EncodableValue(info);
  result_ptr->Success(EncodableValue(map));
}

void FlutterPeerConnection::GetReceivers(
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  EncodableMap map;
  EncodableList info;
  auto receivers = pc->receivers();
  for (scoped_refptr<RTCRtpReceiver> receiver : receivers.std_vector()) {
    info.push_back(EncodableValue(rtpReceiverToMap(receiver)));
  }
  map[EncodableValue("receivers")] = EncodableValue(info);
  result_ptr->Success(EncodableValue(map));
}

void FlutterPeerConnection::RtpSenderSetTrack(
    RTCPeerConnection* pc,
    RTCMediaTrack* track,
    std::string rtpSenderId,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  auto sender = base_->GetRtpSenderById(pc, rtpSenderId);
  if (nullptr == sender.get()) {
    result_ptr->Error("rtpSenderSetTrack", "sender is null");
    return;
  }
  sender->set_track(track);
  result_ptr->Success();
}

void FlutterPeerConnection::RtpSenderSetStream(
    RTCPeerConnection* pc,
    std::vector<std::string> streamIds,
    std::string rtpSenderId,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  auto sender = base_->GetRtpSenderById(pc, rtpSenderId);
  if (nullptr == sender.get()) {
    result_ptr->Error("rtpSenderSetTrack", "sender is null");
    return;
  }
  sender->set_stream_ids(streamIds);
  result_ptr->Success();
}

void FlutterPeerConnection::RtpSenderReplaceTrack(
    RTCPeerConnection* pc,
    RTCMediaTrack* track,
    std::string rtpSenderId,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  auto sender = base_->GetRtpSenderById(pc, rtpSenderId);
  if (nullptr == sender.get()) {
    result_ptr->Error("rtpSenderReplaceTrack", "sender is null");
    return;
  }

  sender->set_track(track);

  result_ptr->Success();
}

scoped_refptr<RTCRtpParameters> FlutterPeerConnection::updateRtpParameters(
    EncodableMap newParameters,
    scoped_refptr<RTCRtpParameters> parameters) {
  EncodableList encodings = findList(newParameters, "encodings");
  auto encoding = encodings.begin();
  auto params = parameters->encodings();
  for (auto param : params.std_vector()) {
    if (encoding != encodings.end()) {
      EncodableMap map = GetValue<EncodableMap>(*encoding);
      EncodableValue value = findEncodableValue(map, "active");
      if (!value.IsNull()) {
        param->set_active(GetValue<bool>(value));
      }
      value = findEncodableValue(map, "rid");
      if (!value.IsNull()) {
        param->set_rid(GetValue<std::string>(value));
      }
      value = findEncodableValue(map, "ssrc");
      if (!value.IsNull()) {
        param->set_ssrc(GetValue<int>(value));
      }
      value = findEncodableValue(map, "maxBitrate");
      if (!value.IsNull()) {
        param->set_max_bitrate_bps(GetValue<int>(value));
      }

      value = findEncodableValue(map, "minBitrate");
      if (!value.IsNull()) {
        param->set_min_bitrate_bps(GetValue<int>(value));
      }

      value = findEncodableValue(map, "maxFramerate");
      if (!value.IsNull()) {
        param->set_max_framerate(GetValue<int>(value));
      }
      value = findEncodableValue(map, "numTemporalLayers");
      if (!value.IsNull()) {
        param->set_num_temporal_layers(GetValue<int>(value));
      }
      value = findEncodableValue(map, "scaleResolutionDownBy");
      if (!value.IsNull()) {
        param->set_scale_resolution_down_by(GetValue<double>(value));
      }
      value = findEncodableValue(map, "scalabilityMode");
      if (!value.IsNull()) {
        param->set_scalability_mode(GetValue<std::string>(value));
      }
      value = findEncodableValue(map, "priority");
      if (!value.IsNull()) {
        param->set_bitrate_priority(stringToBitratePriority(GetValue<std::string>(value)));
      }
      value = findEncodableValue(map, "networkPriority");
      if (!value.IsNull()) {
        param->set_network_priority(stringToRTCPriority(GetValue<std::string>(value)));
      }
      encoding++;
    }
  }
  // encodings() returns copies, so the changes above must be written back.
  parameters->set_encodings(params);

  EncodableValue value =
      findEncodableValue(newParameters, "degradationPreference");
  if (!value.IsNull()) {
    const std::string degradationPreference = GetValue<std::string>(value);
    if (degradationPreference == "maintain-framerate") {
      parameters->SetDegradationPreference(
          libwebrtc::RTCDegradationPreference::MAINTAIN_FRAMERATE);
    } else if (degradationPreference == "maintain-resolution") {
      parameters->SetDegradationPreference(
          libwebrtc::RTCDegradationPreference::MAINTAIN_RESOLUTION);
    } else if (degradationPreference == "balanced") {
      parameters->SetDegradationPreference(
          libwebrtc::RTCDegradationPreference::BALANCED);
    } else if (degradationPreference == "disabled" ||
               degradationPreference ==
                   "maintain-framerate-and-resolution") {
      // Fogata: the name the Dart side sends was ignored. libwebrtc's own DISABLED
      // is the same, but this library turns DISABLED into BALANCED on the way in;
      // MAINTAIN_FRAMERATE_AND_RESOLUTION reaches libwebrtc as its DISABLED.
      parameters->SetDegradationPreference(
          libwebrtc::RTCDegradationPreference::MAINTAIN_FRAMERATE_AND_RESOLUTION);
    }
  }

  return parameters;
}

void FlutterPeerConnection::RtpSenderSetParameters(
    RTCPeerConnection* pc,
    std::string rtpSenderId,
    const EncodableMap& parameters,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());

  auto sender = base_->GetRtpSenderById(pc, rtpSenderId);
  if (nullptr == sender.get()) {
    result_ptr->Error("rtpSenderSetParameters", "sender is null");
    return;
  }

  auto param = sender->parameters();
  param = updateRtpParameters(parameters, param);
  bool success = sender->set_parameters(param);

  EncodableMap map;
  map[EncodableValue("result")] = EncodableValue(success);
  result_ptr->Success(EncodableValue(map));
}

void FlutterPeerConnection::RtpTransceiverStop(
    RTCPeerConnection* pc,
    std::string transceiverId,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());

  auto transceiver = getRtpTransceiverById(pc, transceiverId);
  if (nullptr == transceiver.get()) {
    result_ptr->Error("rtpTransceiverStop", "transceiver is null");
    return;
  }
  transceiver->StopInternal();
  result_ptr->Success();
}

void FlutterPeerConnection::RtpTransceiverGetCurrentDirection(
    RTCPeerConnection* pc,
    std::string transceiverId,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());

  auto transceiver = getRtpTransceiverById(pc, transceiverId);
  if (nullptr == transceiver.get()) {
    result_ptr->Error("rtpTransceiverGetCurrentDirection",
                      "transceiver is null");
    return;
  }
  EncodableMap map;
  map[EncodableValue("result")] = EncodableValue(
      transceiverDirectionString(transceiver->current_direction()));
  result_ptr->Success(EncodableValue(map));
}

void FlutterPeerConnection::SetConfiguration(
    RTCPeerConnection* pc,
    const EncodableMap& configuration,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());

  // TODO pc->SetConfiguration();

  result_ptr->Success();
}

void FlutterPeerConnection::CaptureFrame(
    RTCVideoTrack* track,
    std::string path,
    std::unique_ptr<MethodResultProxy> result) {
  FlutterFrameCapturer capturer(track, path);
  capturer.CaptureFrame(std::move(result));
}

scoped_refptr<RTCRtpTransceiver> FlutterPeerConnection::getRtpTransceiverById(
    RTCPeerConnection* pc,
    std::string id) {
  scoped_refptr<RTCRtpTransceiver> result;
  auto transceivers = pc->transceivers();
  for (scoped_refptr<RTCRtpTransceiver> transceiver :
       transceivers.std_vector()) {
    if (nullptr == result.get() &&
        0 == id.compare(transceiver->transceiver_id().std_string())) {
      result = transceiver;
    }
  }
  return result;
}

void FlutterPeerConnection::RtpTransceiverSetDirection(
    RTCPeerConnection* pc,
    std::string transceiverId,
    std::string direction,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  auto transceiver = getRtpTransceiverById(pc, transceiverId);
  if (nullptr == transceiver.get()) {
    result_ptr->Error("RtpTransceiverSetDirection", " transceiver is null ");
    return;
  }
  auto res = transceiver->SetDirectionWithError(
      stringToTransceiverDirection(direction));
  if (res.std_string() == "") {
    result_ptr->Success();
  } else {
    result_ptr->Error("RtpTransceiverSetDirection", res.std_string());
  }
}

void FlutterPeerConnection::RtpTransceiverSetCodecPreferences(
    RTCPeerConnection* pc,
    std::string transceiverId,
    const EncodableList codecs,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  auto transceiver = getRtpTransceiverById(pc, transceiverId);
  if (nullptr == transceiver.get()) {
    result_ptr->Error("RtpTransceiverSetCodecPreferences",
                      " transceiver is null ");
    return;
  }
  std::vector<scoped_refptr<RTCRtpCodecCapability>> codecList;
  for (auto codec : codecs) {
    auto codecMap = GetValue<EncodableMap>(codec);
    auto codecMimeType = findString(codecMap, "mimeType");
    auto codecClockRate = findInt(codecMap, "clockRate");
    auto codecNumChannels = findInt(codecMap, "channels");
    auto codecSdpFmtpLine = findString(codecMap, "sdpFmtpLine");
    auto codecCapability = RTCRtpCodecCapability::Create();
    if (codecSdpFmtpLine != std::string() && codecSdpFmtpLine.length() != 0)
      codecCapability->set_sdp_fmtp_line(codecSdpFmtpLine);
    codecCapability->set_clock_rate(codecClockRate);
    if (codecNumChannels != -1)
      codecCapability->set_channels(codecNumChannels);
    codecCapability->set_mime_type(codecMimeType);
    codecList.push_back(codecCapability);
  }
  transceiver->SetCodecPreferences(codecList);
  result_ptr->Success();
}

void FlutterPeerConnection::GetSenders(
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());

  EncodableMap map;
  EncodableList info;
  auto senders = pc->senders();
  for (scoped_refptr<RTCRtpSender> sender : senders.std_vector()) {
    info.push_back(EncodableValue(rtpSenderToMap(sender)));
  }
  map[EncodableValue("senders")] = EncodableValue(info);
  result_ptr->Success(EncodableValue(map));
}

void FlutterPeerConnection::AddIceCandidate(
    RTCIceCandidate* candidate,
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  pc->AddCandidate(candidate->sdp_mid(), candidate->sdp_mline_index(),
                   candidate->candidate());

  result->Success();
}

EncodableMap statsToMap(const scoped_refptr<MediaRTCStats>& stats) {
  EncodableMap report_map;
  report_map[EncodableValue("id")] = EncodableValue(stats->id().std_string());
  report_map[EncodableValue("type")] =
      EncodableValue(stats->type().std_string());
  report_map[EncodableValue("timestamp")] =
      EncodableValue(static_cast<double>(stats->timestamp_us()));
  EncodableMap values;
  auto members = stats->Members();
  for (int i = 0; i < members.size(); i++) {
    auto member = members[i];
    switch (member->GetType()) {
      case RTCStatsMember::Type::kBool:
        values[EncodableValue(member->GetName().std_string())] =
            EncodableValue(member->ValueBool());
        break;
      case RTCStatsMember::Type::kInt32:
        values[EncodableValue(member->GetName().std_string())] =
            EncodableValue(member->ValueInt32());
        break;
      case RTCStatsMember::Type::kUint32:
        values[EncodableValue(member->GetName().std_string())] =
            EncodableValue((int64_t)member->ValueUint32());
        break;
      case RTCStatsMember::Type::kInt64:
        values[EncodableValue(member->GetName().std_string())] =
            EncodableValue(member->ValueInt64());
        break;
      case RTCStatsMember::Type::kUint64:
        values[EncodableValue(member->GetName().std_string())] =
            EncodableValue((int64_t)member->ValueUint64());
        break;
      case RTCStatsMember::Type::kDouble:
        values[EncodableValue(member->GetName().std_string())] =
            EncodableValue(member->ValueDouble());
        break;
      case RTCStatsMember::Type::kString:
        values[EncodableValue(member->GetName().std_string())] =
            EncodableValue(member->ValueString().std_string());
        break;
      default:
        break;
    }
  }
  report_map[EncodableValue("values")] = EncodableValue(values);
  return report_map;
}

void FlutterPeerConnection::GetStats(
    const std::string& track_id,
    RTCPeerConnection* pc,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  // Fogata: a track asked for is looked for in this connection's receivers, then its
  // senders, and nowhere else. A lookup of the id among every track first (local ones
  // first) only decided whether to look: an id it did not know, a received track not
  // listed yet, gave the whole report, and the caller's narrow reading silently became
  // a full one.
  if (!track_id.empty()) {
    bool found = false;
    auto receivers = pc->receivers();
    for (auto receiver : receivers.std_vector()) {
      if (receiver->track() && receiver->track()->id().c_string() == track_id) {
        found = true;
        pc->GetStats(
            receiver,
            [result_ptr](const vector<scoped_refptr<MediaRTCStats>> reports) {
              EncodableList list;
              for (int i = 0; i < reports.size(); i++) {
                list.push_back(EncodableValue(statsToMap(reports[i])));
              }
              EncodableMap params;
              params[EncodableValue("stats")] = EncodableValue(list);
              result_ptr->Success(EncodableValue(params));
            },
            [result_ptr](const char* error) {
              result_ptr->Error("GetStats", error);
            });
        return;
      }
    }
    auto senders = pc->senders();
    for (auto sender : senders.std_vector()) {
      if (sender->track() && sender->track()->id().c_string() == track_id) {
        found = true;
        pc->GetStats(
            sender,
            [result_ptr](const vector<scoped_refptr<MediaRTCStats>> reports) {
              EncodableList list;
              for (int i = 0; i < reports.size(); i++) {
                list.push_back(EncodableValue(statsToMap(reports[i])));
              }
              EncodableMap params;
              params[EncodableValue("stats")] = EncodableValue(list);
              result_ptr->Success(EncodableValue(params));
            },
            [result_ptr](const char* error) {
              result_ptr->Error("GetStats", error);
            });
        return;
      }
    }
    if (!found) {
      result_ptr->Error("GetStats", "Track not found");
    }
  } else {
    pc->GetStats(
        [result_ptr](const vector<scoped_refptr<MediaRTCStats>> reports) {
          EncodableList list;
          for (int i = 0; i < reports.size(); i++) {
            list.push_back(EncodableValue(statsToMap(reports[i])));
          }
          EncodableMap params;
          params[EncodableValue("stats")] = EncodableValue(list);
          result_ptr->Success(EncodableValue(params));
        },
        [result_ptr](const char* error) {
          result_ptr->Error("GetStats", error);
        });
  }
}

void FlutterPeerConnection::MediaStreamAddTrack(
    scoped_refptr<RTCMediaStream> stream,
    scoped_refptr<RTCMediaTrack> track,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  std::string kind = track->kind().std_string();
  if (0 == kind.compare("audio")) {
    stream->AddTrack(static_cast<RTCAudioTrack*>(track.get()));
  } else if (0 == kind.compare("video")) {
    stream->AddTrack(static_cast<RTCVideoTrack*>(track.get()));
  }

  result_ptr->Success();
}

void FlutterPeerConnection::MediaStreamRemoveTrack(
    scoped_refptr<RTCMediaStream> stream,
    scoped_refptr<RTCMediaTrack> track,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());
  std::string kind = track->kind().std_string();
  if (0 == kind.compare("audio")) {
    stream->RemoveTrack(static_cast<RTCAudioTrack*>(track.get()));
  } else if (0 == kind.compare("video")) {
    stream->RemoveTrack(static_cast<RTCVideoTrack*>(track.get()));
  }

  result_ptr->Success();
}

void FlutterPeerConnection::AddTrack(
    RTCPeerConnection* pc,
    scoped_refptr<RTCMediaTrack> track,
    std::vector<std::string> streamIds,
    std::unique_ptr<MethodResultProxy> result) {
  std::shared_ptr<MethodResultProxy> result_ptr(result.release());

  // The actual libwebrtc call + result completion. pc->AddTrack() is a proxy
  // that BLOCKS the caller until the signaling thread finishes it (which, for a
  // first audio track, includes the cold RTP-sender/encoder/APM init).
  // Fogata: held for the call, which may run on a thread of its own (below): the
  // application can close and dispose of the connection meanwhile, and the map entry
  // that kept it was its last hold. Everything of libwebrtc's the call holds is let go
  // of while the plugin is there or never: the plugin waits for the call as it goes,
  // before libwebrtc ends, and one still running at its limit keeps what it holds
  // (fogata_worker_fence.h).
  struct Held {
    scoped_refptr<RTCPeerConnection> pc;
    scoped_refptr<RTCMediaTrack> track;
    scoped_refptr<RTCRtpSender> sender;
    std::shared_ptr<MethodResultProxy> result;
  };
  auto held = std::make_unique<Held>();
  held->pc = pc;
  held->track = track;
  held->result = std::move(result_ptr);
  // Fogata: answered only while the plugin is there: on Windows the call below runs on
  // a thread of its own, which the application can outlive, and its answer goes
  // through the plugin's task runner.
  std::shared_ptr<AnswerGate> gate = base_->answer_gate_;
  std::shared_ptr<WorkerFence> fence = base_->worker_fence_;
  auto do_add = [held = std::move(held), streamIds, gate, fence]() mutable {
    if (!fence->Enter()) {
      WorkerFence::Keep(std::move(held));
      return;
    }
    RTCPeerConnection* pc = held->pc.get();
    RTCMediaTrack* track = held->track.get();
    std::string kind = track->kind().std_string();
    if (0 == kind.compare("audio")) {
      held->sender =
          pc->AddTrack(reinterpret_cast<RTCAudioTrack*>(track), streamIds);
    } else if (0 == kind.compare("video")) {
      held->sender =
          pc->AddTrack(reinterpret_cast<RTCVideoTrack*>(track), streamIds);
    }
    if (!fence->Returned()) {
      WorkerFence::Keep(std::move(held));
      return;
    }
    // Fogata: made before the gate's lock, as for addTransceiver.
    std::optional<EncodableValue> answer;
    if (held->sender.get() != nullptr) {
      answer = EncodableValue(rtpSenderToMap(held->sender));
    }
    MethodResultProxy* result = held->result.get();
    AnswerIfOpen(*gate, [&] {
      if (answer) {
        result->Success(std::move(*answer));
      } else {
        // Fogata: no sender (a closed connection, a track of another kind) is an
        // error, as for addTransceiver: an empty success made the Dart side read a
        // sender from nothing (a TypeError instead of the plugin's error).
        result->Error("AddTrack", "AddTrack error");
      }
    });
    fence->Leave(std::move(held));
  };

#ifdef _WIN32
  // the first audio track makes the voice's sender, encoder and audio processing
  // (about 600 ms) — run the blocking
  // proxy call off the platform (UI) thread so a track publish can't freeze the
  // mouse. LiveKit uses addTransceiver for publishing, but keep AddTrack off the
  // UI thread too for any code path that goes through it.
  std::thread(std::move(do_add)).detach();
#else
  do_add();
#endif
}

void FlutterPeerConnection::RemoveTrack(
    RTCPeerConnection* pc,
    std::string senderId,
    std::unique_ptr<MethodResultProxy> result) {
  auto sender = base_->GetRtpSenderById(pc, senderId);
  if (nullptr == sender.get()) {
    result->Error("RemoveTrack", "not find RtpSender ");
    return;
  }

  EncodableMap map;
  map[EncodableValue("result")] = EncodableValue(pc->RemoveTrack(sender));

  result->Success(EncodableValue(map));
}

FlutterPeerConnectionObserver::FlutterPeerConnectionObserver(
    FlutterWebRTCBase* base,
    scoped_refptr<RTCPeerConnection> peerconnection,
    BinaryMessenger* messenger,
    TaskRunner* task_runner,
    const std::string& channel_name,
    std::string& peerConnectionId)
    : event_channel_(EventChannelProxy::Create(messenger, task_runner, channel_name)),
      peerconnection_(peerconnection),
      base_(base),
      id_(peerConnectionId) {
  peerconnection->RegisterRTCPeerConnectionObserver(this);
}


void FlutterPeerConnectionObserver::OnSignalingState(RTCSignalingState state) {
  EncodableMap params;
  params[EncodableValue("event")] = "signalingState";
  params[EncodableValue("state")] = signalingStateString(state);
  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnPeerConnectionState(
    RTCPeerConnectionState state) {
  EncodableMap params;
  params[EncodableValue("event")] = "peerConnectionState";
  params[EncodableValue("state")] = peerConnectionStateString(state);
  event_channel_->Success(EncodableValue(params));
}


void FlutterPeerConnectionObserver::OnIceGatheringState(
    RTCIceGatheringState state) {
  EncodableMap params;
  params[EncodableValue("event")] = "iceGatheringState";
  params[EncodableValue("state")] = iceGatheringStateString(state);
  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnIceConnectionState(
    RTCIceConnectionState state) {
  EncodableMap params;
  params[EncodableValue("event")] = "iceConnectionState";
  params[EncodableValue("state")] = iceConnectionStateString(state);
  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnIceCandidate(
    scoped_refptr<RTCIceCandidate> candidate) {
  EncodableMap params;
  params[EncodableValue("event")] = "onCandidate";
  EncodableMap cand;
  cand[EncodableValue("candidate")] =
      EncodableValue(candidate->candidate().std_string());
  cand[EncodableValue("sdpMLineIndex")] =
      EncodableValue(candidate->sdp_mline_index());
  cand[EncodableValue("sdpMid")] =
      EncodableValue(candidate->sdp_mid().std_string());
  params[EncodableValue("candidate")] = EncodableValue(cand);
  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnAddStream(
    scoped_refptr<RTCMediaStream> stream) {
  std::string streamId = stream->id().std_string();

  EncodableMap params;
  params[EncodableValue("event")] = "onAddStream";
  params[EncodableValue("streamId")] = EncodableValue(streamId);
  EncodableList audioTracks;
  auto audio_tracks = stream->audio_tracks();
  for (scoped_refptr<RTCAudioTrack> track : audio_tracks.std_vector()) {
    EncodableMap audioTrack;
    audioTrack[EncodableValue("id")] = EncodableValue(track->id().std_string());
    audioTrack[EncodableValue("label")] =
        EncodableValue(track->id().std_string());
    audioTrack[EncodableValue("kind")] =
        EncodableValue(track->kind().std_string());
    audioTrack[EncodableValue("enabled")] = EncodableValue(track->enabled());
    audioTrack[EncodableValue("remote")] = EncodableValue(true);
    audioTrack[EncodableValue("readyState")] = "live";

    audioTracks.push_back(EncodableValue(audioTrack));
  }
  params[EncodableValue("audioTracks")] = EncodableValue(audioTracks);

  EncodableList videoTracks;
  auto video_tracks = stream->video_tracks();
  for (scoped_refptr<RTCVideoTrack> track : video_tracks.std_vector()) {
    EncodableMap videoTrack;

    videoTrack[EncodableValue("id")] = EncodableValue(track->id().std_string());
    videoTrack[EncodableValue("label")] =
        EncodableValue(track->id().std_string());
    videoTrack[EncodableValue("kind")] =
        EncodableValue(track->kind().std_string());
    videoTrack[EncodableValue("enabled")] = EncodableValue(track->enabled());
    videoTrack[EncodableValue("remote")] = EncodableValue(true);
    videoTrack[EncodableValue("readyState")] = "live";

    videoTracks.push_back(EncodableValue(videoTrack));
  }
  remote_.AddStream(streamId, scoped_refptr<RTCMediaStream>(stream));
  params[EncodableValue("videoTracks")] = EncodableValue(videoTracks);

  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnRemoveStream(
    scoped_refptr<RTCMediaStream> stream) {
  EncodableMap params;
  params[EncodableValue("event")] = "onRemoveStream";
  params[EncodableValue("streamId")] =
      EncodableValue(stream->label().std_string());
  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnAddTrack(
    vector<scoped_refptr<RTCMediaStream>> streams,
    scoped_refptr<RTCRtpReceiver> receiver) {
  auto track = receiver->track();
  if (track.get()) {
    remote_.AddTrack(track->id().std_string(), track);
  }

  std::vector<scoped_refptr<RTCMediaStream>> mediaStreams;
  for (scoped_refptr<RTCMediaStream> stream : streams.std_vector()) {
    mediaStreams.push_back(stream);
    EncodableMap params;
    params[EncodableValue("event")] = "onAddTrack";
    params[EncodableValue("streamId")] =
        EncodableValue(stream->label().std_string());
    params[EncodableValue("trackId")] =
        EncodableValue(track->id().std_string());

    EncodableMap audioTrack;
    audioTrack[EncodableValue("id")] = EncodableValue(track->id().std_string());
    audioTrack[EncodableValue("label")] =
        EncodableValue(track->id().std_string());
    audioTrack[EncodableValue("kind")] =
        EncodableValue(track->kind().std_string());
    audioTrack[EncodableValue("enabled")] = EncodableValue(track->enabled());
    audioTrack[EncodableValue("remote")] = EncodableValue(true);
    audioTrack[EncodableValue("readyState")] = "live";
    params[EncodableValue("track")] = EncodableValue(audioTrack);

    event_channel_->Success(EncodableValue(params));
  }
}

void FlutterPeerConnectionObserver::OnTrack(
    scoped_refptr<RTCRtpTransceiver> transceiver) {
  auto receiver = transceiver->receiver();
  auto track = receiver->track();
  if (track.get()) {
    remote_.AddTrack(track->id().std_string(), track);
  }
  EncodableMap params;
  EncodableList streams_info;
  auto streams = receiver->streams();
  for (scoped_refptr<RTCMediaStream> item : streams.std_vector()) {
    streams_info.push_back(EncodableValue(mediaStreamToMap(item, id_)));
  }
  params[EncodableValue("event")] = "onTrack";
  params[EncodableValue("streams")] = EncodableValue(streams_info);
  params[EncodableValue("track")] =
      EncodableValue(mediaTrackToMap(receiver->track()));
  params[EncodableValue("receiver")] =
      EncodableValue(rtpReceiverToMap(receiver));
  params[EncodableValue("transceiver")] =
      EncodableValue(transceiverToMap(transceiver));

  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnRemoveTrack(
    scoped_refptr<RTCRtpReceiver> receiver) {
  auto track = receiver->track();
  if (track.get()) {
    remote_.RemoveTrack(track->id().std_string());
  }

  EncodableMap params;
  params[EncodableValue("event")] = "onRemoveTrack";
  params[EncodableValue("trackId")] = EncodableValue(track->id().std_string());
  params[EncodableValue("track")] = EncodableValue(mediaTrackToMap(track));
  params[EncodableValue("receiver")] =
      EncodableValue(rtpReceiverToMap(receiver));
  event_channel_->Success(EncodableValue(params));
}

// void FlutterPeerConnectionObserver::OnRemoveTrack(
//    scoped_refptr<RTCMediaStream> stream,
//    scoped_refptr<RTCMediaTrack> track) {

//    EncodableMap params;
//    params[EncodableValue("event")] = "onRemoveTrack";
//    params[EncodableValue("streamId")] = stream->label();
//    params[EncodableValue("trackId")] = track->id();
//
//    EncodableMap videoTrack;
//    videoTrack[EncodableValue("id")] = track->id();
//    videoTrack[EncodableValue("label")] = track->id();
//    videoTrack[EncodableValue("kind")] = track->kind();
//    videoTrack[EncodableValue("enabled")] = track->enabled();
//    videoTrack[EncodableValue("remote")] = true;
//    videoTrack[EncodableValue("readyState")] = "live";
//    params[EncodableValue("track")] = videoTrack;
//
//    event_channel_->Success(EncodableValue(params));

//}

void FlutterPeerConnectionObserver::OnDataChannel(
    scoped_refptr<RTCDataChannel> data_channel) {
  int channel_id = data_channel->id();
  std::string channel_uuid = base_->GenerateUUID();

  std::string event_channel =
      "FlutterWebRTC/dataChannelEvent" + id_ + channel_uuid;

  std::unique_ptr<FlutterRTCDataChannelObserver> observer(
      new FlutterRTCDataChannelObserver(data_channel, base_->messenger_,
                                        base_->task_runner_,
                                        event_channel));

  base_->lock();
  base_->data_channel_observers_[channel_uuid] = std::move(observer);
  base_->unlock();

  EncodableMap params;
  params[EncodableValue("event")] = "didOpenDataChannel";
  params[EncodableValue("id")] = EncodableValue(channel_id);
  params[EncodableValue("label")] =
      EncodableValue(SanitizeUtf8ForFlutter(data_channel->label().std_string()));
  params[EncodableValue("flutterId")] = EncodableValue(channel_uuid);
  event_channel_->Success(EncodableValue(params));
}

void FlutterPeerConnectionObserver::OnRenegotiationNeeded() {
  EncodableMap params;
  params[EncodableValue("event")] = "onRenegotiationNeeded";
  event_channel_->Success(EncodableValue(params));
}

scoped_refptr<RTCMediaStream> FlutterPeerConnectionObserver::MediaStreamForId(
    const std::string& id) {
  return remote_.StreamFor(id);
}

scoped_refptr<RTCMediaTrack> FlutterPeerConnectionObserver::MediaTrackForId(
    const std::string& id) {
  return remote_.TrackFor(
      id,
      [](const scoped_refptr<RTCMediaStream>& remoteStream,
         const std::string& wanted) -> scoped_refptr<RTCMediaTrack> {
        auto audio_tracks = remoteStream->audio_tracks();
        for (auto track : audio_tracks.std_vector()) {
          if (track->id().std_string() == wanted) {
            return track;
          }
        }
        auto video_tracks = remoteStream->video_tracks();
        for (auto track : video_tracks.std_vector()) {
          if (track->id().std_string() == wanted) {
            return track;
          }
        }
        return nullptr;
      });
}

void FlutterPeerConnectionObserver::RemoveStreamForId(const std::string& id) {
  remote_.RemoveStream(id);
}

}  // namespace flutter_webrtc_plugin
