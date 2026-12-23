#ifndef FOGATA_VIDEO_COMMON_STREAM_SIZE_H_
#define FOGATA_VIDEO_COMMON_STREAM_SIZE_H_

// The size of a video's pictures as its stream's own headers give it, which is what a decoder
// makes room for. The container gives a size too, and a file can say 640 by 480 there and
// 16383 by 16383 in its stream, in its first picture or in any later one. The players of macOS
// and Windows check what the container says and the pictures one after the other: for up to two
// seconds before any decoder runs, and a video with more to read goes on being checked, many
// times faster than it plays, as it is played, and stops at a size too large (audits 21-Dec,
// NA205; 22-Dec; 23-Dec). Whoever jumps far ahead meanwhile can be ahead of that; the players
// then still refuse the picture once decoded. On Linux GStreamer's parsers give the stream's.
//
// Plain C++ with no system in it, so that common/test/stream_size_test.cpp tries it anywhere.
// It reads a received file's bytes: every read is within them (Bits).

#include <cstddef>
#include <cstdint>
#include <vector>

namespace fogata_video {

// The largest picture played: 8K (7680 by 4320 pixels), no side longer than 8192. Each
// picture is copied as width * height * 4 bytes, and a file can claim far more.
constexpr uint32_t kMaxSide = 8192;
constexpr uint64_t kMaxPixels = uint64_t{7680} * 4320;

inline bool PictureAllowed(uint64_t width, uint64_t height) {
  return width > 0 && height > 0 && width <= kMaxSide && height <= kMaxSide &&
         width * height <= kMaxPixels;
}

enum class StreamCodec { kH264, kH265, kVp8, kVp9, kAv1, kMpeg4, kJpeg };

// What a header says of its pictures' size.
enum class SizeSaid {
  kNone,       // No header with a size here.
  kAllowed,    // One or more, all of a size played.
  kTooLarge,   // One larger, or one that cannot be read.
};

namespace stream_size {

// Bits of a header, from the first of each byte; past the end they are 0 and `ok` is false.
class Bits {
 public:
  Bits(const uint8_t* data, size_t size) : data_(data), size_(size) {}

  uint32_t Read(int count) {
    uint32_t value = 0;
    for (int i = 0; i < count; i++) value = (value << 1) | One();
    return value;
  }
  void Skip(int count) {
    for (int i = 0; i < count; i++) One();
  }
  // An Exp-Golomb number, ue(v) (se(v) takes the same bits); AV1's uvlc() is the same.
  uint64_t Golomb() {
    int zeros = 0;
    while (One() == 0) {
      if (!ok_ || ++zeros > 32) {
        ok_ = false;
        return 0;
      }
    }
    uint64_t value = 0;
    for (int i = 0; i < zeros; i++) value = (value << 1) | One();
    return (uint64_t{1} << zeros) - 1 + value;
  }
  bool ok() const { return ok_; }

 private:
  uint32_t One() {
    if (at_ / 8 >= size_) {
      ok_ = false;
      return 0;
    }
    const uint32_t bit = (data_[at_ / 8] >> (7 - at_ % 8)) & 1;
    at_++;
    return bit;
  }

  const uint8_t* data_;
  size_t size_;
  size_t at_ = 0;
  bool ok_ = true;
};

inline SizeSaid Said(bool ok, uint64_t width, uint64_t height) {
  return ok && PictureAllowed(width, height) ? SizeSaid::kAllowed : SizeSaid::kTooLarge;
}

// A number of two bytes, the first the high one.
inline uint32_t Two(uint8_t high, uint8_t low) { return uint32_t{high} << 8 | low; }

inline SizeSaid Worse(SizeSaid a, SizeSaid b) { return a > b ? a : b; }

// A side without what is cropped of it, when that only makes up for whole blocks (64 at most):
// 1080 rows are stored as 1088. A larger crop is decoded whole, and counts.
inline uint64_t Side(uint64_t coded, uint64_t cropped) {
  return cropped < 64 && cropped < coded ? coded - cropped : coded;
}

// The bytes of a NAL unit without the 03 put after two zeros. Only its start is wanted: a
// sequence header is far smaller than this.
inline std::vector<uint8_t> Unescaped(const uint8_t* data, size_t size) {
  constexpr size_t kMost = 64 * 1024;
  std::vector<uint8_t> out;
  int zeros = 0;
  for (size_t i = 0; i < size && out.size() < kMost; i++) {
    if (zeros >= 2 && data[i] == 3) {
      zeros = 0;
      continue;
    }
    zeros = data[i] == 0 ? zeros + 1 : 0;
    out.push_back(data[i]);
  }
  return out;
}

// H.264's sequence parameter set (7.3.2.1.1), after its NAL unit's header.
inline SizeSaid H264Sps(const std::vector<uint8_t>& sps) {
  Bits b(sps.data(), sps.size());
  const uint32_t profile = b.Read(8);
  b.Skip(16);  // constraints, level
  b.Golomb();  // its id
  uint64_t chroma = 1;
  bool separate = false;
  for (uint32_t high : {100u, 110u, 122u, 244u, 44u, 83u, 86u, 118u, 128u, 138u,
                        139u, 134u, 135u}) {
    if (profile != high) continue;
    chroma = b.Golomb();
    if (chroma == 3) separate = b.Read(1) != 0;
    b.Golomb();  // bit depths
    b.Golomb();
    b.Skip(1);
    if (b.Read(1) != 0) {
      for (int i = 0; i < (chroma == 3 ? 12 : 8); i++) {
        if (b.Read(1) == 0) continue;
        // A scaling list: it ends early where the next scale comes to 0.
        int64_t last = 8;
        int64_t next = 8;
        for (int j = 0; j < (i < 6 ? 16 : 64) && b.ok(); j++) {
          if (next != 0) {
            const int64_t code = static_cast<int64_t>(b.Golomb());
            const int64_t delta = (code & 1) != 0 ? (code + 1) / 2 : -(code / 2);
            next = ((last + delta) % 256 + 256) % 256;
          }
          if (next != 0) last = next;
        }
      }
    }
    break;
  }
  b.Golomb();  // log2_max_frame_num
  const uint64_t order = b.Golomb();
  if (order == 0) {
    b.Golomb();
  } else if (order == 1) {
    b.Skip(1);
    b.Golomb();
    b.Golomb();
    const uint64_t cycle = b.Golomb();
    if (cycle > 255) return SizeSaid::kTooLarge;
    for (uint64_t i = 0; i < cycle; i++) b.Golomb();
  }
  b.Golomb();  // reference frames
  b.Skip(1);
  const uint64_t across = b.Golomb() + 1;
  const uint64_t down = b.Golomb() + 1;
  const uint64_t fields = b.Read(1) != 0 ? 1 : 2;  // frame_mbs_only_flag
  if (fields == 2) b.Skip(1);
  b.Skip(1);
  uint64_t crop_x = 0;
  uint64_t crop_y = 0;
  if (b.Read(1) != 0) {
    const bool planes = chroma != 0 && !separate;
    crop_x = (b.Golomb() + b.Golomb()) * (planes && chroma != 3 ? 2 : 1);
    crop_y = (b.Golomb() + b.Golomb()) * (planes && chroma == 1 ? 2 : 1) * fields;
  }
  return Said(b.ok(), Side(across * 16, crop_x), Side(down * 16 * fields, crop_y));
}

// H.265's sequence parameter set (7.3.2.2.1), after its NAL unit's header.
inline SizeSaid H265Sps(const std::vector<uint8_t>& sps) {
  Bits b(sps.data(), sps.size());
  b.Skip(4);
  const int layers = static_cast<int>(b.Read(3));  // sps_max_sub_layers_minus1
  b.Skip(1);
  b.Skip(96);  // the general profile, tier and level
  bool profiles[8] = {};
  bool levels[8] = {};
  for (int i = 0; i < layers; i++) {
    profiles[i] = b.Read(1) != 0;
    levels[i] = b.Read(1) != 0;
  }
  if (layers > 0) b.Skip(2 * (8 - layers));
  for (int i = 0; i < layers; i++) {
    if (profiles[i]) b.Skip(88);
    if (levels[i]) b.Skip(8);
  }
  b.Golomb();  // its id
  const uint64_t chroma = b.Golomb();
  if (chroma == 3) b.Skip(1);
  const uint64_t width = b.Golomb();
  const uint64_t height = b.Golomb();
  uint64_t crop_x = 0;
  uint64_t crop_y = 0;
  if (b.Read(1) != 0) {
    crop_x = (b.Golomb() + b.Golomb()) * (chroma == 1 || chroma == 2 ? 2 : 1);
    crop_y = (b.Golomb() + b.Golomb()) * (chroma == 1 ? 2 : 1);
  }
  return Said(b.ok(), Side(width, crop_x), Side(height, crop_y));
}

// One NAL unit: a sequence parameter set's size, none for any other.
inline SizeSaid Nal(StreamCodec codec, const uint8_t* data, size_t size) {
  if (codec == StreamCodec::kH264) {
    if (size < 1 || (data[0] & 0x1F) != 7) return SizeSaid::kNone;
    return H264Sps(Unescaped(data + 1, size - 1));
  }
  // Those of a further layer (nuh_layer_id: the other eye of a spatial video) are written
  // otherwise, and only a decoder of them reads them.
  if (size < 2 || ((data[0] >> 1) & 0x3F) != 33) return SizeSaid::kNone;
  if (((data[0] & 1) << 5 | data[1] >> 3) != 0) return SizeSaid::kNone;
  return H265Sps(Unescaped(data + 2, size - 2));
}

// NAL units each after a start code (00 00 01), as in Annex B of both.
inline SizeSaid StartCodes(StreamCodec codec, const uint8_t* data, size_t size) {
  SizeSaid said = SizeSaid::kNone;
  size_t unit = size;  // where the current unit starts; none yet
  for (size_t i = 0; i + 3 <= size; i++) {
    if (data[i] != 0 || data[i + 1] != 0 || data[i + 2] != 1) continue;
    if (unit < i) said = Worse(said, Nal(codec, data + unit, i - unit));
    unit = i + 3;
    i += 2;
  }
  if (unit < size) said = Worse(said, Nal(codec, data + unit, size - unit));
  return said;
}

// NAL units each after its length in `bytes` bytes, as MP4 and Matroska store them.
inline SizeSaid Lengths(StreamCodec codec, size_t bytes, const uint8_t* data, size_t size) {
  SizeSaid said = SizeSaid::kNone;
  size_t at = 0;
  while (size - at >= bytes) {
    size_t length = 0;
    for (size_t i = 0; i < bytes; i++) length = length << 8 | data[at + i];
    at += bytes;
    if (length > size - at) length = size - at;
    said = Worse(said, Nal(codec, data + at, length));
    at += length;
  }
  return said;
}

// The parameter sets of an avcC or hvcC record, each after its length in two bytes.
inline SizeSaid Record(StreamCodec codec, const uint8_t* data, size_t size) {
  SizeSaid said = SizeSaid::kNone;
  // How many groups of them, and what comes before each group's count.
  size_t at = codec == StreamCodec::kH264 ? 5 : 23;
  if (size < at) return SizeSaid::kTooLarge;
  const int groups = codec == StreamCodec::kH264 ? 1 : data[22];
  for (int g = 0; g < groups; g++) {
    size_t count = 0;
    if (codec == StreamCodec::kH264) {
      if (size - at < 1) return SizeSaid::kTooLarge;
      count = data[at] & 0x1F;
      at += 1;
    } else {
      if (size - at < 3) return SizeSaid::kTooLarge;
      count = Two(data[at + 1], data[at + 2]);
      at += 3;
    }
    for (size_t i = 0; i < count; i++) {
      if (size - at < 2) return SizeSaid::kTooLarge;
      const size_t length = Two(data[at], data[at + 1]);
      at += 2;
      if (length > size - at) return SizeSaid::kTooLarge;
      said = Worse(said, Nal(codec, data + at, length));
      at += length;
    }
  }
  return said;
}

// A VP8 frame (RFC 6386, 9.1): key frames give their size.
inline SizeSaid Vp8(const uint8_t* data, size_t size) {
  if (size < 10 || (data[0] & 1) != 0) return SizeSaid::kNone;
  if (data[3] != 0x9D || data[4] != 0x01 || data[5] != 0x2A) return SizeSaid::kTooLarge;
  return Said(true, Two(data[7], data[6]) & 0x3FFF, Two(data[9], data[8]) & 0x3FFF);
}

// VP9's colours (7.2.2), as `profile` gives them.
inline void Vp9Colours(Bits* b, uint32_t profile) {
  if (profile >= 2) b->Skip(1);
  if (b->Read(3) != 7) {  // any but RGB
    b->Skip(1);
    if (profile == 1 || profile == 3) b->Skip(3);
  } else if (profile == 1 || profile == 3) {
    b->Skip(1);
  }
}

// A VP9 frame's uncompressed header (7.2): key frames give their size, those of no other
// picture (intra only) too, and the rest may give one of their own.
inline SizeSaid Vp9Frame(const uint8_t* data, size_t size) {
  Bits b(data, size);
  if (b.Read(2) != 2) return SizeSaid::kNone;
  const uint32_t low = b.Read(1);
  const uint32_t profile = low | b.Read(1) << 1;
  if (profile == 3) b.Skip(1);
  if (b.Read(1) != 0) return SizeSaid::kNone;  // shows a frame it already has
  const bool key = b.Read(1) == 0;
  const bool shown = b.Read(1) != 0;
  const bool resilient = b.Read(1) != 0;
  const bool intra = !key && !shown && b.Read(1) != 0;
  if (!key && !resilient) b.Skip(2);
  if (key || intra) {
    if (b.Read(24) != 0x498342) return SizeSaid::kTooLarge;
    if (key || profile > 0) Vp9Colours(&b, profile);
    if (intra) b.Skip(8);
  } else {
    b.Skip(8 + 3 * 4);  // the pictures it goes by
    for (int i = 0; i < 3; i++) {
      if (b.Read(1) != 0) return SizeSaid::kNone;  // of the size of one of them
    }
  }
  const uint64_t width = uint64_t{b.Read(16)} + 1;
  const uint64_t height = uint64_t{b.Read(16)} + 1;
  return Said(b.ok(), width, height);
}

// A VP9 sample: a frame, or several with their lengths at its end (Annex B, superframes).
inline SizeSaid Vp9(const uint8_t* data, size_t size) {
  if (size == 0) return SizeSaid::kNone;
  const uint8_t marker = data[size - 1];
  const size_t frames = (marker & 7u) + 1;
  const size_t bytes = ((marker >> 3) & 3u) + 1;
  const size_t index = 2 + bytes * frames;
  if ((marker & 0xE0) != 0xC0 || size < index || data[size - index] != marker) {
    return Vp9Frame(data, size);
  }
  SizeSaid said = SizeSaid::kNone;
  size_t at = 0;
  for (size_t f = 0; f < frames; f++) {
    size_t length = 0;
    for (size_t i = 0; i < bytes; i++) {
      length |= size_t{data[size - index + 1 + f * bytes + i]} << (8 * i);
    }
    if (length > size - index - at) return SizeSaid::kTooLarge;
    if (length > 0) said = Worse(said, Vp9Frame(data + at, length));
    at += length;
  }
  return said;
}

// AV1's sequence header (5.5): the largest size of its frames.
inline SizeSaid Av1Sequence(const uint8_t* data, size_t size) {
  Bits b(data, size);
  b.Skip(4);  // profile, still picture
  if (b.Read(1) != 0) {  // reduced_still_picture_header
    b.Skip(5);
  } else {
    bool model = false;
    int delay = 0;
    if (b.Read(1) != 0) {  // timing_info
      b.Skip(64);
      if (b.Read(1) != 0) b.Golomb();
      model = b.Read(1) != 0;
      if (model) {
        delay = static_cast<int>(b.Read(5)) + 1;
        b.Skip(42);
      }
    }
    const bool display = b.Read(1) != 0;
    const int points = static_cast<int>(b.Read(5)) + 1;
    for (int i = 0; i < points; i++) {
      b.Skip(12);
      if (b.Read(5) > 7) b.Skip(1);
      if (model && b.Read(1) != 0) b.Skip(2 * delay + 1);
      if (display && b.Read(1) != 0) b.Skip(4);
    }
  }
  const int wide = static_cast<int>(b.Read(4)) + 1;
  const int high = static_cast<int>(b.Read(4)) + 1;
  const uint64_t width = uint64_t{b.Read(wide)} + 1;
  const uint64_t height = uint64_t{b.Read(high)} + 1;
  return Said(b.ok(), width, height);
}

// AV1's units (OBUs, 5.3), one after the other.
inline SizeSaid Av1(const uint8_t* data, size_t size) {
  SizeSaid said = SizeSaid::kNone;
  size_t at = 0;
  while (at < size) {
    const uint8_t header = data[at++];
    if ((header & 0x04) != 0 && at < size) at++;  // its extension
    size_t length = size - at;
    if ((header & 0x02) != 0) {
      uint64_t told = 0;
      for (int i = 0; i < 8; i++) {
        if (at >= size) return SizeSaid::kTooLarge;
        const uint8_t byte = data[at++];
        told |= uint64_t{byte & 0x7Fu} << (7 * i);
        if ((byte & 0x80) == 0) break;
      }
      if (told > size - at) return SizeSaid::kTooLarge;
      length = static_cast<size_t>(told);
    }
    if (((header >> 3) & 0x0F) == 1) said = Worse(said, Av1Sequence(data + at, length));
    at += length;
  }
  return said;
}

// MPEG-4 Part 2's video object layer (6.2.3), after its start code.
inline SizeSaid Mpeg4Layer(const uint8_t* data, size_t size) {
  Bits b(data, size);
  b.Skip(9);
  uint32_t version = 1;
  if (b.Read(1) != 0) {
    version = b.Read(4);
    b.Skip(3);
  }
  if (b.Read(4) == 15) b.Skip(16);  // the pixels' shape
  if (b.Read(1) != 0) {
    b.Skip(3);
    if (b.Read(1) != 0) b.Skip(79);
  }
  const uint32_t shape = b.Read(2);
  if (shape == 3 && version != 1) b.Skip(4);
  b.Skip(1);
  const uint32_t resolution = b.Read(16);
  b.Skip(1);
  if (b.Read(1) != 0) {  // fixed_vop_rate: as many bits as hold the resolution less one
    int bits = 1;
    while (bits < 16 && resolution > (uint32_t{1} << bits)) bits++;
    b.Skip(bits);
  }
  // Only a rectangle gives its size here; no other shape is in videos people send.
  if (shape != 0) return SizeSaid::kTooLarge;
  b.Skip(1);
  const uint32_t width = b.Read(13);
  b.Skip(1);
  const uint32_t height = b.Read(13);
  return Said(b.ok(), width, height);
}

// An esds box's contents (ISO/IEC 14496-14, 14496-1 7.2.6): descriptors one in another, each
// with its kind and length, whose innermost holds the headers. Only that one is looked at: a
// bitrate beside it can look like a start code (audit 23-Dec). False when it is none, or none
// that can be read: then all of it is looked at.
inline bool Descriptor(uint8_t kind, const uint8_t** data, size_t* size) {
  if (*size < 2 || (*data)[0] != kind) return false;
  size_t at = 1;
  size_t length = 0;
  for (int i = 0; i < 4; i++) {
    if (at >= *size) return false;
    const uint8_t byte = (*data)[at++];
    length = length << 7 | (byte & 0x7Fu);
    if ((byte & 0x80) == 0) break;
  }
  if (length > *size - at) return false;
  *data += at;
  *size = length;
  return true;
}

inline bool Leave(size_t bytes, const uint8_t** data, size_t* size) {
  if (*size < bytes) return false;
  *data += bytes;
  *size -= bytes;
  return true;
}

inline bool Esds(const uint8_t** data, size_t* size) {
  const uint8_t* at = *data;
  size_t left = *size;
  if (left < 5 || at[0] != 0 || at[1] != 0 || at[2] != 0 || at[3] != 0) return false;
  if (!Leave(4, &at, &left) || !Descriptor(3, &at, &left) || left < 3) return false;
  const uint8_t flags = at[2];
  if (!Leave(3, &at, &left)) return false;
  if ((flags & 0x80) != 0 && !Leave(2, &at, &left)) return false;
  if ((flags & 0x40) != 0 && (left < 1 || !Leave(size_t{at[0]} + 1, &at, &left))) return false;
  if ((flags & 0x20) != 0 && !Leave(2, &at, &left)) return false;
  if (!Descriptor(4, &at, &left) || !Leave(13, &at, &left)) return false;
  // Without headers of its own the samples have them.
  if (left == 0) {
    *size = 0;
    return true;
  }
  if (!Descriptor(5, &at, &left)) return false;
  *data = at;
  *size = left;
  return true;
}

inline SizeSaid Mpeg4(const uint8_t* data, size_t size) {
  SizeSaid said = SizeSaid::kNone;
  for (size_t i = 0; i + 4 <= size; i++) {
    if (data[i] != 0 || data[i + 1] != 0 || data[i + 2] != 1) continue;
    if ((data[i + 3] & 0xF0) != 0x20) continue;
    said = Worse(said, Mpeg4Layer(data + i + 4, size - i - 4));
  }
  return said;
}

// A JPEG's frame header (B.2.2).
inline SizeSaid Jpeg(const uint8_t* data, size_t size) {
  if (size < 2 || data[0] != 0xFF || data[1] != 0xD8) return SizeSaid::kNone;
  size_t at = 2;
  while (at + 4 <= size) {
    if (data[at] != 0xFF) {  // bytes between segments, which decoders skip
      at++;
      continue;
    }
    const uint8_t marker = data[at + 1];
    if (marker == 0xFF) {
      at++;
      continue;
    }
    if (marker == 0 || marker == 1 || (marker >= 0xD0 && marker <= 0xD8)) {
      at += 2;
      continue;
    }
    if (marker == 0xD9) return SizeSaid::kNone;
    const bool frame = marker >= 0xC0 && marker <= 0xCF && marker != 0xC4 &&
                       marker != 0xC8 && marker != 0xCC;
    if (frame) {
      if (size - at < 9) return SizeSaid::kTooLarge;
      return Said(true, Two(data[at + 7], data[at + 8]), Two(data[at + 5], data[at + 6]));
    }
    at += 2 + size_t{Two(data[at + 2], data[at + 3])};
  }
  return SizeSaid::kNone;
}

}  // namespace stream_size

// The size said by what a container keeps apart from the pictures for their decoder: an avcC,
// hvcC or av1C box's contents, sequence headers after start codes (as Media Foundation gives
// them), or, for MPEG-4 Part 2, an esds box's contents or anything else that holds its headers.
inline SizeSaid ConfigSize(StreamCodec codec, const uint8_t* data, size_t size) {
  using namespace stream_size;
  if (data == nullptr || size == 0) return SizeSaid::kNone;
  switch (codec) {
    case StreamCodec::kH264:
    case StreamCodec::kH265:
      // A record starts with its version, 1; start codes with a zero.
      return data[0] == 1 ? Record(codec, data, size) : StartCodes(codec, data, size);
    case StreamCodec::kAv1:
      // The box starts with its marker and version, and has four bytes of its own. Anything
      // else kept there (Media Foundation names no form for it) is left to the first sample,
      // which starts with the sequence header.
      if (data[0] != 0x81) return SizeSaid::kNone;
      return size < 4 ? SizeSaid::kTooLarge : Av1(data + 4, size - 4);
    case StreamCodec::kMpeg4:
      Esds(&data, &size);
      return Mpeg4(data, size);
    default:
      return SizeSaid::kNone;
  }
}

// How many bytes give each NAL unit's length in the samples of a track with this avcC or hvcC
// box; 0 (start codes) when it is no such box.
inline int NalLengthBytes(StreamCodec codec, const uint8_t* data, size_t size) {
  const size_t at = codec == StreamCodec::kH264 ? 4 : 21;
  if (codec != StreamCodec::kH264 && codec != StreamCodec::kH265) return 0;
  return data != nullptr && size > at && data[0] == 1 ? (data[at] & 3) + 1 : 0;
}

// The size said by a sample, still compressed: H.264 and H.265 with each unit's length in
// `nal_length` bytes, or after start codes when it is 0.
inline SizeSaid SampleSize(StreamCodec codec, int nal_length, const uint8_t* data,
                           size_t size) {
  using namespace stream_size;
  if (data == nullptr || size == 0) return SizeSaid::kNone;
  switch (codec) {
    case StreamCodec::kH264:
    case StreamCodec::kH265:
      return nal_length > 0
                 ? Lengths(codec, static_cast<size_t>(nal_length), data, size)
                 : StartCodes(codec, data, size);
    case StreamCodec::kVp8:
      return Vp8(data, size);
    case StreamCodec::kVp9:
      return Vp9(data, size);
    case StreamCodec::kAv1:
      return Av1(data, size);
    case StreamCodec::kMpeg4:
      return Mpeg4(data, size);
    case StreamCodec::kJpeg:
      return Jpeg(data, size);
  }
  return SizeSaid::kNone;
}

}  // namespace fogata_video

#endif  // FOGATA_VIDEO_COMMON_STREAM_SIZE_H_
