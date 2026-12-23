#include "StreamSize.h"

#include <unistd.h>

#include <cerrno>
#include <vector>

#include "../../common/stream_size.h"

namespace {

using fogata_video::SizeSaid;
using fogata_video::StreamCodec;

constexpr uint32_t Four(const char (&name)[5]) {
  return uint32_t(uint8_t(name[0])) << 24 | uint32_t(uint8_t(name[1])) << 16 |
         uint32_t(uint8_t(name[2])) << 8 | uint32_t(uint8_t(name[3]));
}

// The video codecs codecsAllowed (OpenedVideo.swift) takes; false for any other.
bool CodecOf(uint32_t four, StreamCodec* codec) {
  switch (four) {
    case Four("avc1"):
      *codec = StreamCodec::kH264;
      return true;
    case Four("hvc1"):
    case Four("hev1"):
      *codec = StreamCodec::kH265;
      return true;
    case Four("vp08"):
      *codec = StreamCodec::kVp8;
      return true;
    case Four("vp09"):
      *codec = StreamCodec::kVp9;
      return true;
    case Four("av01"):
      *codec = StreamCodec::kAv1;
      return true;
    case Four("mp4v"):
      *codec = StreamCodec::kMpeg4;
      return true;
    case Four("jpeg"):
    case Four("dmb1"):
      *codec = StreamCodec::kJpeg;
      return true;
    default:
      return false;
  }
}

// The most bytes a compressed picture is read of: none played comes near it.
constexpr int64_t kMostSample = 64 * 1024 * 1024;

// `size` bytes of `file` from `offset`; false when they are not all there.
bool ReadAt(int file, int64_t offset, uint8_t* into, size_t size) {
  while (size > 0) {
    const ssize_t got = pread(file, into, size, offset);
    if (got < 0 && errno == EINTR) continue;
    if (got <= 0) return false;
    into += got;
    offset += got;
    size -= static_cast<size_t>(got);
  }
  return true;
}

// The units of a sample of H.264 or H.265, each after its length in `bytes` bytes: their
// lengths and kinds are read a little at a time, and whole only those that give a size.
bool UnitsAllowed(StreamCodec codec, size_t bytes, int file, int64_t offset, int64_t size) {
  uint8_t piece[4096];
  int64_t from = 0;  // where `piece` was read from, and how much of it there is
  int64_t held = 0;
  std::vector<uint8_t> unit;
  const auto wanted = static_cast<int64_t>(bytes);
  for (int64_t at = 0; size - at >= wanted;) {
    // The length, and the unit's first byte, which says what it is.
    const int64_t need = size - at > wanted ? wanted + 1 : wanted;
    if (at < from || at + need > from + held) {
      from = at;
      held = size - at < int64_t{sizeof piece} ? size - at : int64_t{sizeof piece};
      if (!ReadAt(file, offset + from, piece, static_cast<size_t>(held))) return false;
    }
    const uint8_t* head = piece + (at - from);
    int64_t length = 0;
    for (size_t i = 0; i < bytes; i++) length = length << 8 | head[i];
    at += wanted;
    if (length > size - at) length = size - at;
    if (length > 0) {
      const uint8_t first = head[bytes];
      const bool sizes = codec == StreamCodec::kH264 ? (first & 0x1F) == 7
                                                     : ((first >> 1) & 0x3F) == 33;
      if (sizes) {
        // Far larger than any is: only its start is looked at.
        unit.resize(static_cast<size_t>(length < 128 * 1024 ? length : 128 * 1024));
        if (!ReadAt(file, offset + at, unit.data(), unit.size()) ||
            fogata_video::stream_size::Nal(codec, unit.data(), unit.size()) ==
                SizeSaid::kTooLarge) {
          return false;
        }
      }
    }
    at += length;
  }
  return true;
}

}  // namespace

bool fogata_video_config_allowed(uint32_t four, const uint8_t* data, size_t size) {
  StreamCodec codec;
  return CodecOf(four, &codec) &&
         fogata_video::ConfigSize(codec, data, size) != SizeSaid::kTooLarge;
}

bool fogata_video_sample_allowed(uint32_t four, const uint8_t* config, size_t config_size,
                                 int file, int64_t offset, int64_t size) {
  StreamCodec codec;
  if (!CodecOf(four, &codec) || offset < 0 || size < 0 || size > kMostSample) return false;
  const int nal_length = fogata_video::NalLengthBytes(codec, config, config_size);
  if (nal_length > 0) {
    return UnitsAllowed(codec, static_cast<size_t>(nal_length), file, offset, size);
  }
  std::vector<uint8_t> sample(static_cast<size_t>(size));
  return ReadAt(file, offset, sample.data(), sample.size()) &&
         fogata_video::SampleSize(codec, 0, sample.data(), sample.size()) !=
             SizeSaid::kTooLarge;
}
