// Checks stream_size.h, which the macOS and Windows players read a stream's own picture size
// with before any decoder runs:
//   c++ -std=c++17 -Wall -Wextra -Werror stream_size_test.cpp -o /tmp/t && /tmp/t clip.mp4
// The clip is the integration tests' (H.264, 480 by 270); the other headers are written here
// as each codec's specification lays them out.
#include "../stream_size.h"

#include <cstdio>
#include <fstream>
#include <iterator>
#include <string>
#include <vector>

namespace {

using fogata_video::ConfigSize;
using fogata_video::SampleSize;
using fogata_video::SizeSaid;
using fogata_video::StreamCodec;
using Bytes = std::vector<uint8_t>;

int failures = 0;

void Check(bool ok, const std::string& what) {
  std::printf("%s: %s\n", ok ? "ok  " : "FAIL", what.c_str());
  if (!ok) failures++;
}

// Writes bits, from the first of each byte.
class Writer {
 public:
  Writer& Put(int count, uint64_t value) {
    for (int i = count - 1; i >= 0; i--) {
      if (at_ % 8 == 0) bytes.push_back(0);
      bytes.back() |= static_cast<uint8_t>(((value >> i) & 1) << (7 - at_ % 8));
      at_++;
    }
    return *this;
  }
  Writer& Ue(uint64_t value) {
    int bits = 0;
    while ((value + 1) >> (bits + 1) != 0) bits++;
    return Put(bits, 0).Put(bits + 1, value + 1);
  }
  Bytes bytes;

 private:
  size_t at_ = 0;
};

Bytes operator+(Bytes a, const Bytes& b) {
  a.insert(a.end(), b.begin(), b.end());
  return a;
}

// With the 03 a NAL unit has after two zeros.
Bytes Escaped(const Bytes& nal) {
  Bytes out;
  int zeros = 0;
  for (uint8_t byte : nal) {
    if (zeros >= 2 && byte <= 3) {
      out.push_back(3);
      zeros = 0;
    }
    zeros = byte == 0 ? zeros + 1 : 0;
    out.push_back(byte);
  }
  return out;
}

// An SPS of `across` by `down` macroblocks, `crop` rows of chroma cropped at the bottom; a
// High profile one has scaling lists.
Bytes H264(uint32_t across, uint32_t down, uint32_t crop = 0, bool high = false,
           bool fields = false) {
  Writer w;
  w.Put(8, 0x67).Put(8, high ? 100 : 66).Put(8, 0).Put(8, 51).Ue(0);
  if (high) {
    w.Ue(1).Ue(0).Ue(0).Put(1, 0).Put(1, 1);
    w.Put(1, 1);  // a list of 16 whose second scale is 0: it ends there
    w.Ue(0).Ue(16);  // 0, then -8
    for (int i = 1; i < 8; i++) w.Put(1, 0);
  }
  w.Ue(0).Ue(1).Put(1, 0).Ue(0).Ue(0).Ue(2).Ue(3).Ue(4);  // an order count of type 1
  w.Ue(1).Put(1, 0).Ue(across - 1).Ue(down - 1).Put(1, fields ? 0 : 1);
  if (fields) w.Put(1, 0);
  w.Put(1, 1).Put(1, crop > 0 ? 1 : 0);
  if (crop > 0) w.Ue(0).Ue(0).Ue(0).Ue(crop);
  w.Put(1, 0).Put(1, 1);
  return Escaped(w.bytes);
}

Bytes H265(uint32_t width, uint32_t height, uint32_t crop = 0, int layers = 0, int layer = 0) {
  Writer w;
  w.Put(1, 0).Put(6, 33).Put(6, layer).Put(3, 1);
  w.Put(4, 0).Put(3, layers).Put(1, 1);
  w.Put(8, 1).Put(32, 0x60000000).Put(48, 0x900000000000).Put(8, 153);
  for (int i = 0; i < layers; i++) w.Put(2, 3);
  if (layers > 0) w.Put(2 * (8 - layers), 0);
  for (int i = 0; i < layers; i++) w.Put(48, 1).Put(40, 0).Put(8, 90);
  w.Ue(0).Ue(1).Ue(width).Ue(height).Put(1, crop > 0 ? 1 : 0);
  if (crop > 0) w.Ue(0).Ue(0).Ue(0).Ue(crop);
  w.Ue(0).Ue(0).Put(1, 1);
  return Escaped(w.bytes);
}

Bytes Avcc(const Bytes& sps) {
  Bytes out = {1, 66, 0, 51, 0xFF, 0xE1, static_cast<uint8_t>(sps.size() >> 8),
               static_cast<uint8_t>(sps.size())};
  return out + sps + Bytes{1, 0, 2, 0x68, 0xCE};
}

Bytes Hvcc(const Bytes& sps) {
  Bytes out(23, 0);
  out[0] = 1;
  out[21] = 3;
  out[22] = 2;
  out = out + Bytes{0x20, 0, 1, 0, 3, 0x40, 1, 0x0C, 0x21, 0, 1,
                    static_cast<uint8_t>(sps.size() >> 8), static_cast<uint8_t>(sps.size())};
  return out + sps;
}

Bytes Length4(const Bytes& nal) {
  const auto n = static_cast<uint32_t>(nal.size());
  return Bytes{static_cast<uint8_t>(n >> 24), static_cast<uint8_t>(n >> 16),
               static_cast<uint8_t>(n >> 8), static_cast<uint8_t>(n)} +
         nal;
}

Bytes Vp9(uint32_t width, uint32_t height, int profile = 0) {
  Writer w;
  w.Put(2, 2).Put(1, profile & 1).Put(1, profile >> 1);
  if (profile == 3) w.Put(1, 0);
  w.Put(1, 0).Put(1, 0).Put(1, 1).Put(1, 0).Put(24, 0x498342);
  if (profile >= 2) w.Put(1, 0);
  w.Put(3, 2).Put(1, 0);
  if (profile == 1 || profile == 3) w.Put(3, 0);
  return w.Put(16, width - 1).Put(16, height - 1).Put(16, 0).bytes;
}

// A frame after a key frame: of the size of one before it, or of its own; `alone`, one that
// goes by no other picture.
Bytes Vp9Later(uint32_t width, uint32_t height, bool alone = false) {
  Writer w;
  w.Put(2, 2).Put(2, 0).Put(1, 0).Put(1, 1).Put(1, alone ? 0 : 1).Put(1, 0);
  if (alone) {
    w.Put(1, 1).Put(2, 0).Put(24, 0x498342).Put(8, 1);
  } else {
    w.Put(2, 0).Put(8, 1).Put(12, 0);
    if (width == 0) return w.Put(1, 1).Put(16, 0).bytes;
    w.Put(3, 0);
  }
  return w.Put(16, width - 1).Put(16, height - 1).Put(16, 0).bytes;
}

// Two frames in one sample, with their lengths after them.
Bytes Together(const Bytes& a, const Bytes& b) {
  const uint8_t marker = 0xC1;
  return a + b + Bytes{marker, static_cast<uint8_t>(a.size()), static_cast<uint8_t>(b.size()),
                       marker};
}

// A temporal delimiter, then a sequence header, as a sample starts.
Bytes Av1(uint32_t width, uint32_t height, bool timed = false) {
  Writer w;
  w.Put(3, 0).Put(1, 0).Put(1, 0);
  if (timed) {
    w.Put(1, 1).Put(32, 1).Put(32, 30).Put(1, 1).Ue(5).Put(1, 1).Put(5, 9).Put(32, 1);
    w.Put(5, 0).Put(5, 0).Put(1, 1).Put(5, 1);
    for (int i = 0; i < 2; i++) {
      w.Put(12, 1).Put(5, 9).Put(1, 1).Put(1, 1).Put(10, 3).Put(10, 3).Put(1, 0);
      w.Put(1, 1).Put(4, 2);
    }
  } else {
    w.Put(1, 0).Put(1, 0).Put(5, 0).Put(12, 0).Put(5, 4);
  }
  w.Put(4, 15).Put(4, 15).Put(16, width - 1).Put(16, height - 1).Put(16, 0);
  return Bytes{0x12, 0x00, 0x0A, static_cast<uint8_t>(w.bytes.size())} + w.bytes;
}

Bytes Vp8(uint32_t width, uint32_t height) {
  return {0x10, 0, 0, 0x9D, 0x01, 0x2A, static_cast<uint8_t>(width),
          static_cast<uint8_t>(width >> 8), static_cast<uint8_t>(height),
          static_cast<uint8_t>(height >> 8), 0};
}

Bytes Mpeg4(uint32_t width, uint32_t height) {
  Writer w;
  w.Put(1, 0).Put(8, 1).Put(1, 1).Put(4, 2).Put(3, 1).Put(4, 15).Put(16, 0x0101);
  w.Put(1, 1).Put(2, 1).Put(1, 1).Put(1, 0).Put(2, 0).Put(1, 1).Put(16, 30000).Put(1, 1);
  w.Put(1, 1).Put(15, 1001).Put(1, 1).Put(13, width).Put(1, 1).Put(13, height).Put(1, 1);
  return Bytes{0, 0, 1, 0xB0, 1, 0, 0, 1, 0x00, 0, 0, 1, 0x20} + w.bytes;
}

Bytes Jpeg(uint32_t width, uint32_t height) {
  return Bytes{0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0xFF, 0xC0, 0xFF, 0xC4, 0, 3, 7, 0xFF, 0xFF, 0xC0,
               0, 11, 8} +
         Bytes{static_cast<uint8_t>(height >> 8), static_cast<uint8_t>(height),
               static_cast<uint8_t>(width >> 8), static_cast<uint8_t>(width), 1, 1, 0x11, 0};
}

SizeSaid Config(StreamCodec codec, const Bytes& data) {
  return ConfigSize(codec, data.data(), data.size());
}

SizeSaid Sample(StreamCodec codec, int nal_length, const Bytes& data) {
  return SampleSize(codec, nal_length, data.data(), data.size());
}

constexpr SizeSaid kAllowed = SizeSaid::kAllowed;
constexpr SizeSaid kTooLarge = SizeSaid::kTooLarge;
constexpr SizeSaid kNone = SizeSaid::kNone;

// Whatever the bytes, no read goes past them (AddressSanitizer says so in tools/check.sh on
// Linux) and it ends: each header cut at every length, and with each of its bytes changed.
void Damaged(StreamCodec codec, const Bytes& data) {
  for (size_t size = 0; size <= data.size(); size++) {
    const Bytes cut(data.begin(), data.begin() + static_cast<std::ptrdiff_t>(size));
    Config(codec, cut);
    for (int nal_length : {0, 1, 2, 4}) Sample(codec, nal_length, cut);
  }
  for (size_t i = 0; i < data.size(); i++) {
    for (int value : {0x00, 0x01, 0x7F, 0x80, 0xFF}) {
      Bytes changed = data;
      changed[i] = static_cast<uint8_t>(value);
      Config(codec, changed);
      for (int nal_length : {0, 4}) Sample(codec, nal_length, changed);
    }
  }
}

}  // namespace

int main(int argc, char** argv) {
  const Bytes start = {0, 0, 0, 1};
  const StreamCodec h264 = StreamCodec::kH264;
  const StreamCodec h265 = StreamCodec::kH265;

  if (argc > 1) {
    std::ifstream in(argv[1], std::ios::binary);
    const std::string clip(std::istreambuf_iterator<char>(in), {});
    const size_t box = clip.find("avcC");
    Check(box != std::string::npos, "the clip has an avcC box");
    if (box != std::string::npos) {
      size_t size = 0;
      for (size_t i = box - 4; i < box; i++) size = size << 8 | static_cast<uint8_t>(clip[i]);
      Bytes record(clip.begin() + static_cast<std::ptrdiff_t>(box + 4),
                   clip.begin() + static_cast<std::ptrdiff_t>(box - 4 + size));
      Check(Config(h264, record) == kAllowed, "the clip's own SPS is read, and allowed");
      Check(fogata_video::NalLengthBytes(h264, record.data(), record.size()) == 4,
            "its samples give each unit's length in 4 bytes");
    }
  }

  Check(Config(h264, Avcc(H264(120, 68, 4))) == kAllowed, "H.264 of 1920 by 1080");
  Check(Config(h264, Avcc(H264(480, 270))) == kAllowed, "H.264 of 7680 by 4320");
  Check(Config(h264, Avcc(H264(480, 136, 8, true, true))) == kAllowed,
        "H.264 of 7680 by 4320 in fields, stored as 4352 rows, with scaling lists");
  Check(Config(h264, Avcc(H264(480, 271))) == kTooLarge, "H.264 of 7680 by 4336 is not");
  Check(Config(h264, Avcc(H264(1023, 1023))) == kTooLarge, "H.264 of 16368 by 16368 is not");
  Check(Config(h264, Avcc(H264(1023, 1023, 8000))) == kTooLarge,
        "nor is it with most of it cropped, which is decoded whole");
  Check(Config(h264, start + H264(1023, 1023) + start + Bytes{0x68, 0xCE}) == kTooLarge,
        "nor after start codes, as Media Foundation gives it");
  Check(Sample(h264, 4, Length4({0x09, 0x10}) + Length4(H264(1023, 1023)) +
                            Length4({0x65, 0x88})) == kTooLarge,
        "nor in a sample, after another unit");
  Check(Sample(h264, 0, start + Bytes{0x09, 0x10} + start + H264(1023, 1023)) == kTooLarge,
        "nor in a sample with start codes");
  Check(Sample(h264, 4, Length4({0x65, 0x88, 0x84})) == kNone, "a picture alone says no size");
  Check(Config(h264, Avcc({0x67, 66, 0, 51})) == kTooLarge, "an SPS cut short is not allowed");

  Check(Config(h265, Hvcc(H265(3840, 2160))) == kAllowed, "H.265 of 3840 by 2160");
  Check(Config(h265, Hvcc(H265(7680, 4352, 16, 2))) == kAllowed,
        "H.265 of 7680 by 4320 stored as 4352 rows, in layers of time");
  Check(Config(h265, Hvcc(H265(16383, 16383))) == kTooLarge, "H.265 of 16383 by 16383 is not");
  Check(Config(h265, Hvcc(H265(16384, 16384, 0, 3))) == kTooLarge, "nor in layers of time");
  Check(Sample(h265, 4, Length4(H265(16383, 16383))) == kTooLarge, "nor in a sample");
  Check(Sample(h265, 0, start + H265(16383, 16383)) == kTooLarge, "nor after start codes");
  Check(Config(h265, Hvcc(H265(16383, 16383, 0, 0, 1))) == kNone,
        "the SPS of a spatial video's other eye is left alone");

  for (int profile = 0; profile < 4; profile++) {
    Check(Sample(StreamCodec::kVp9, 0, Vp9(1920, 1080, profile)) == kAllowed &&
              Sample(StreamCodec::kVp9, 0, Vp9(65536, 16, profile)) == kTooLarge,
          "VP9, profile " + std::to_string(profile));
  }
  Check(Sample(StreamCodec::kVp9, 0, Vp9Later(0, 0)) == kNone,
        "a VP9 frame of the size of those before it");
  Check(Sample(StreamCodec::kVp9, 0, Vp9Later(1280, 720)) == kAllowed &&
            Sample(StreamCodec::kVp9, 0, Vp9Later(16384, 16384)) == kTooLarge,
        "one that gives a size of its own");
  Check(Sample(StreamCodec::kVp9, 0, Vp9Later(1280, 720, true)) == kAllowed &&
            Sample(StreamCodec::kVp9, 0, Vp9Later(16384, 16384, true)) == kTooLarge,
        "and one that goes by no other picture");
  Check(Sample(StreamCodec::kVp9, 0, Together(Vp9(640, 480), Vp9(1280, 720))) == kAllowed &&
            Sample(StreamCodec::kVp9, 0, Together(Vp9(640, 480), Vp9(16384, 16384))) ==
                kTooLarge,
        "each of several VP9 frames in a sample");
  Check(Sample(StreamCodec::kAv1, 0, Av1(3840, 2160)) == kAllowed &&
            Sample(StreamCodec::kAv1, 0, Av1(3840, 2160, true)) == kAllowed,
        "AV1 of 3840 by 2160, plain and with its times");
  Check(Sample(StreamCodec::kAv1, 0, Av1(65536, 65536)) == kTooLarge &&
            Sample(StreamCodec::kAv1, 0, Av1(65536, 16, true)) == kTooLarge,
        "AV1 of 65536 by 65536 is not");
  Check(Config(StreamCodec::kAv1, Bytes{0x81, 0, 0, 0} + Av1(16384, 16384)) == kTooLarge,
        "nor in its av1C box");
  Check(Config(StreamCodec::kAv1, {0x81, 0, 0, 0}) == kNone, "an av1C box with no header");
  Check(Sample(StreamCodec::kVp8, 0, Vp8(1280, 720)) == kAllowed &&
            Sample(StreamCodec::kVp8, 0, Vp8(16383, 16383)) == kTooLarge,
        "VP8");
  Check(Config(StreamCodec::kMpeg4, Bytes{3, 0x80, 0x22} + Mpeg4(640, 480)) == kAllowed &&
            Config(StreamCodec::kMpeg4, Mpeg4(8191, 8191)) == kTooLarge &&
            Sample(StreamCodec::kMpeg4, 0, Mpeg4(8191, 8191)) == kTooLarge,
        "MPEG-4 Part 2");
  // A buffer of 0 and a bitrate of 19.2 Mbit/s: 00 00 00 01 24 F8 00, as a start code reads.
  const Bytes esds = {0, 0, 0, 0, 3, 0x80, 0x80, 0x80, 0, 0, 1, 0, 4, 0, 0x20, 0x11,
                      0, 0, 0, 0x01, 0x24, 0xF8, 0x00, 0x01, 0x24, 0xF8, 0x00, 5, 0};
  auto box = [&esds](const Bytes& headers) {
    Bytes out = esds + headers;
    out[8] = static_cast<uint8_t>(out.size() - 9);
    out[13] = static_cast<uint8_t>(out.size() - 14);
    out[28] = static_cast<uint8_t>(headers.size());
    return out;
  };
  Check(Config(StreamCodec::kMpeg4, box(Mpeg4(640, 480))) == kAllowed &&
            Config(StreamCodec::kMpeg4, box(Mpeg4(8191, 8191))) == kTooLarge,
        "in its esds box, whatever bitrate that says (audit 23-Dec)");
  Bytes cut = box(Mpeg4(8191, 8191));
  cut[8] = 127;
  Check(Config(StreamCodec::kMpeg4, cut) == kTooLarge, "or that lies of its lengths");
  Damaged(StreamCodec::kMpeg4, box(Mpeg4(640, 480)));
  Damaged(StreamCodec::kVp9, Together(Vp9(640, 480), Vp9Later(1280, 720, true)));
  Check(Sample(StreamCodec::kJpeg, 0, Jpeg(160, 90)) == kAllowed &&
            Sample(StreamCodec::kJpeg, 0, Jpeg(8200, 16)) == kTooLarge,
        "Motion JPEG");

  Damaged(h264, Avcc(H264(480, 136, 8, true, true)));
  Damaged(h264, start + H264(480, 136, 8, true, true));
  Damaged(h264, Length4(H264(120, 68, 4)));
  Damaged(h265, Hvcc(H265(7680, 4352, 16, 2)));
  Damaged(h265, Length4(H265(7680, 4352, 16, 2)));
  Damaged(StreamCodec::kVp9, Vp9(1920, 1080, 3));
  Damaged(StreamCodec::kAv1, Av1(3840, 2160, true));
  Damaged(StreamCodec::kVp8, Vp8(1280, 720));
  Damaged(StreamCodec::kMpeg4, Mpeg4(640, 480));
  Damaged(StreamCodec::kJpeg, Jpeg(160, 90));

  std::printf(failures == 0 ? "all passed\n" : "%d failed\n", failures);
  return failures == 0 ? 0 : 1;
}
