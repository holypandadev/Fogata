#include "StreamSize.h"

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

}  // namespace

bool fogata_video_config_allowed(uint32_t four, const uint8_t* data, size_t size) {
  StreamCodec codec;
  return CodecOf(four, &codec) &&
         fogata_video::ConfigSize(codec, data, size) != SizeSaid::kTooLarge;
}

bool fogata_video_sample_allowed(uint32_t four, const uint8_t* config, size_t config_size,
                                 const uint8_t* data, size_t size) {
  StreamCodec codec;
  if (!CodecOf(four, &codec)) return false;
  const int nal_length = fogata_video::NalLengthBytes(codec, config, config_size);
  return fogata_video::SampleSize(codec, nal_length, data, size) != SizeSaid::kTooLarge;
}
