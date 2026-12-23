#ifndef FOGATA_VIDEO_MACOS_STREAM_SIZE_H_
#define FOGATA_VIDEO_MACOS_STREAM_SIZE_H_

// ../../common/stream_size.h for OpenedVideo.swift, which cannot call C++: C functions, with
// a codec by the four characters a track's format description gives it.

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Whether `size` bytes a track keeps for its decoder (its avcC, hvcC, av1C or esds box's
// contents) say no picture larger than may be played, nor one that cannot be read.
bool fogata_video_config_allowed(uint32_t codec, const uint8_t* _Nullable data, size_t size);

// The same of a sample, still compressed: the `size` bytes from `offset` of the file open as
// `file`; `config` is the box above, or none. Of H.264 and H.265 only the units that can give a
// size are read. False when it cannot be read, or none played comes near its size.
bool fogata_video_sample_allowed(uint32_t codec, const uint8_t* _Nullable config,
                                 size_t config_size, int file, int64_t offset, int64_t size);

#ifdef __cplusplus
}
#endif

#endif  // FOGATA_VIDEO_MACOS_STREAM_SIZE_H_
