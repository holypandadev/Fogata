#ifndef FLUTTER_WEBRTC_PIPEWIRE_LOST_H_
#define FLUTTER_WEBRTC_PIPEWIRE_LOST_H_

#include <pipewire/pipewire.h>

#include <cerrno>
#include <cstdint>

namespace flutter_webrtc_plugin {

// Whether an error a PipeWire core tells of (its error event) ends the connection. libpipewire
// tells the end of one with the core's own id and whatever ended it: -EPIPE as the server goes
// away, another code when the socket or a message fails. The server says -ENOENT with that
// same id for a call on an object it no longer has ("unknown resource"), as when a stream of
// another application goes while this end still binds it: the connection goes on (audit
// 22-Dec).
inline bool ConnectionLost(uint32_t id, int res) {
  return id == PW_ID_CORE && res != -ENOENT;
}

}  // namespace flutter_webrtc_plugin

#endif  // FLUTTER_WEBRTC_PIPEWIRE_LOST_H_
