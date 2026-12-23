#include "video_probe.h"

#include <mferror.h>
#include <propidl.h>
#include <wincodec.h>
#include <wrl/client.h>

#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <cstring>
#include <functional>
#include <mutex>
#include <set>
#include <system_error>
#include <thread>

using Microsoft::WRL::ComPtr;

namespace fogata_video {

MediaThread::MediaThread() {
  CoInitializeEx(nullptr, COINIT_MULTITHREADED);
  // Started once for the process and never shut down: work a probe gave up on may still
  // be ending in Media Foundation's own threads, which a shutdown would pull the
  // platform from under (the next probe then crashed).
  static std::once_flag started;
  std::call_once(started, [] { MFStartup(MF_VERSION, MFSTARTUP_LITE); });
}

MediaThread::~MediaThread() { CoUninitialize(); }

namespace {

// A JPEG of `width` x `height` BGRX pixels, made at most `max_width` wide.
bool EncodeJpeg(const std::vector<uint8_t>& bgrx, UINT width, UINT height,
                int max_width, std::vector<uint8_t>* out) {
  ComPtr<IWICImagingFactory> wic;
  if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr,
                              CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&wic)))) {
    return false;
  }
  ComPtr<IWICBitmap> bitmap;
  if (FAILED(wic->CreateBitmapFromMemory(
          width, height, GUID_WICPixelFormat32bppBGR, width * 4,
          static_cast<UINT>(bgrx.size()), const_cast<BYTE*>(bgrx.data()),
          &bitmap))) {
    return false;
  }
  const UINT w = width > static_cast<UINT>(max_width) ? max_width : width;
  const UINT h = (std::max)(1u, height * w / width);
  ComPtr<IWICBitmapScaler> scaler;
  ComPtr<IWICFormatConverter> converter;
  if (FAILED(wic->CreateBitmapScaler(&scaler)) ||
      FAILED(scaler->Initialize(bitmap.Get(), w, h,
                                WICBitmapInterpolationModeFant)) ||
      FAILED(wic->CreateFormatConverter(&converter)) ||
      FAILED(converter->Initialize(scaler.Get(), GUID_WICPixelFormat24bppBGR,
                                   WICBitmapDitherTypeNone, nullptr, 0,
                                   WICBitmapPaletteTypeCustom))) {
    return false;
  }
  ComPtr<IStream> stream;
  ComPtr<IWICBitmapEncoder> encoder;
  ComPtr<IWICBitmapFrameEncode> frame;
  ComPtr<IPropertyBag2> props;
  if (FAILED(CreateStreamOnHGlobal(nullptr, TRUE, &stream)) ||
      FAILED(wic->CreateEncoder(GUID_ContainerFormatJpeg, nullptr, &encoder)) ||
      FAILED(encoder->Initialize(stream.Get(), WICBitmapEncoderNoCache)) ||
      FAILED(encoder->CreateNewFrame(&frame, &props))) {
    return false;
  }
  PROPBAG2 option = {};
  option.pstrName = const_cast<LPOLESTR>(L"ImageQuality");
  VARIANT quality;
  VariantInit(&quality);
  quality.vt = VT_R4;
  quality.fltVal = 0.75f;
  props->Write(1, &option, &quality);
  WICPixelFormatGUID format = GUID_WICPixelFormat24bppBGR;
  if (FAILED(frame->Initialize(props.Get())) ||
      FAILED(frame->SetSize(w, h)) ||
      FAILED(frame->SetPixelFormat(&format)) ||
      FAILED(frame->WriteSource(converter.Get(), nullptr)) ||
      FAILED(frame->Commit()) || FAILED(encoder->Commit())) {
    return false;
  }
  STATSTG stat = {};
  if (FAILED(stream->Stat(&stat, STATFLAG_NONAME))) return false;
  out->resize(static_cast<size_t>(stat.cbSize.QuadPart));
  LARGE_INTEGER start = {};
  stream->Seek(start, STREAM_SEEK_SET, nullptr);
  ULONG read = 0;
  stream->Read(out->data(), static_cast<ULONG>(out->size()), &read);
  out->resize(read);
  return read > 0;
}

}  // namespace

// Codecs of newer SDKs, by the FOURCC their subtype is made from (mfapi.h's rule).
static GUID FourccSubtype(DWORD fourcc) {
  GUID guid = MFVideoFormat_Base;
  guid.Data1 = fourcc;
  return guid;
}
// MFAudioFormat_Vorbis, as the Windows 10 SDK defines it.
static const GUID kVorbis = {
    0x8D2FD10B, 0x5841, 0x4a6b, {0x89, 0x05, 0x58, 0x8F, 0xEC, 0x1A, 0xDE, 0xD9}};

bool CodecAllowed(const GUID& major, const GUID& subtype) {
  if (major == MFMediaType_Video) {
    for (const GUID& known : {MFVideoFormat_VP80, MFVideoFormat_VP90,
                              FourccSubtype(MAKEFOURCC('A', 'V', '0', '1')),
                              MFVideoFormat_H264, MFVideoFormat_H264_ES,
                              MFVideoFormat_HEVC, MFVideoFormat_HEVC_ES,
                              MFVideoFormat_MP4V, MFVideoFormat_MP4S,
                              MFVideoFormat_M4S2, MFVideoFormat_MJPG}) {
      if (subtype == known) return true;
    }
    return false;
  }
  if (major == MFMediaType_Audio) {
    for (const GUID& known : {MFAudioFormat_AAC, MFAudioFormat_ADTS, MFAudioFormat_MP3,
                              MFAudioFormat_MPEG,
                              FourccSubtype(MAKEFOURCC('O', 'p', 'u', 's')), kVorbis,
                              MFAudioFormat_PCM, MFAudioFormat_Float}) {
      if (subtype == known) return true;
    }
    return false;
  }
  // Nothing else is decoded: no subtitles, no other kind of stream.
  return true;
}

// Which of the codecs of CodecAllowed a video stream's subtype is.
static StreamCodec CodecOf(const GUID& subtype) {
  if (subtype == MFVideoFormat_H264 || subtype == MFVideoFormat_H264_ES) {
    return StreamCodec::kH264;
  }
  if (subtype == MFVideoFormat_HEVC || subtype == MFVideoFormat_HEVC_ES) {
    return StreamCodec::kH265;
  }
  if (subtype == MFVideoFormat_VP80) return StreamCodec::kVp8;
  if (subtype == MFVideoFormat_VP90) return StreamCodec::kVp9;
  if (subtype == FourccSubtype(MAKEFOURCC('A', 'V', '0', '1'))) return StreamCodec::kAv1;
  if (subtype == MFVideoFormat_MJPG) return StreamCodec::kJpeg;
  return StreamCodec::kMpeg4;
}

// Whether the headers a video stream's type carries for its decoder say no size too large:
// the file's index can say another than its stream does (audit 22-Dec).
static bool HeadersAllowed(IMFMediaType* type, const GUID& subtype) {
  for (const GUID& key : {MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_USER_DATA}) {
    UINT8* blob = nullptr;
    UINT32 size = 0;
    if (FAILED(type->GetAllocatedBlob(key, &blob, &size))) continue;
    const bool allowed = ConfigSize(CodecOf(subtype), blob, size) != SizeSaid::kTooLarge;
    CoTaskMemFree(blob);
    if (!allowed) return false;
  }
  return true;
}

// Whether a compressed sample of a stream of `type` says no size too large itself: a decoder
// takes the headers among the pictures over those of the index.
static bool SampleAllowed(IMFMediaType* type, IMFSample* sample) {
  GUID subtype = GUID_NULL;
  ComPtr<IMFMediaBuffer> buffer;
  BYTE* data = nullptr;
  DWORD length = 0;
  if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) ||
      FAILED(sample->ConvertToContiguousBuffer(&buffer)) ||
      FAILED(buffer->Lock(&data, nullptr, &length))) {
    return false;
  }
  // Media Foundation gives H.264 and H.265 with start codes (mfapi.h's subtypes).
  const bool allowed = SampleSize(CodecOf(subtype), 0, data, length) != SizeSaid::kTooLarge;
  buffer->Unlock();
  return allowed;
}

// How many answers with no sample (a gap in the stream, say) are taken before one.
constexpr int kMostReads = 200;

bool CodecsAllowed(IMFSourceReader* reader) {
  // Every stream is looked at: a file of more than this many is not read at all, or one
  // past them would be decoded unchecked (audit 21-Dec, NA212).
  constexpr DWORD kMostStreams = 64;
  bool any = false;
  for (DWORD stream = 0;; stream++) {
    ComPtr<IMFMediaType> type;
    const HRESULT hr = reader->GetNativeMediaType(stream, 0, &type);
    if (hr == MF_E_INVALIDSTREAMNUMBER) break;
    if (FAILED(hr) || stream >= kMostStreams) return false;
    GUID major = GUID_NULL;
    GUID subtype = GUID_NULL;
    if (FAILED(type->GetGUID(MF_MT_MAJOR_TYPE, &major)) ||
        FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) ||
        !CodecAllowed(major, subtype)) {
      return false;
    }
    // Pictures the file says are larger than may be shown: refused before a decoder makes
    // room for one (audit 21-Dec, NA205).
    UINT32 width = 0;
    UINT32 height = 0;
    if (major == MFMediaType_Video &&
        SUCCEEDED(MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &width, &height)) &&
        width > 0 && height > 0 && !SizeAllowed(width, height)) {
      return false;
    }
    if (major == MFMediaType_Video && !HeadersAllowed(type.Get(), subtype)) return false;
    any = true;
  }
  return any;
}

struct SizeCheck::Reading {
  ComPtr<IMFSourceReader> reader;
  // The video streams not read to their end yet.
  std::set<DWORD> left;
  // Those that gave a picture.
  std::set<DWORD> seen;
  // Answers with no sample since the last one.
  int empty = 0;
};

SizeCheck::SizeCheck() = default;
SizeCheck::~SizeCheck() = default;

bool SizeCheck::Open(const HeldVideo& video) {
  auto reading = std::make_unique<Reading>();
  ComPtr<IMFByteStream> stream;
  if (!video.NewStream(&stream) ||
      FAILED(MFCreateSourceReaderFromByteStream(stream.Get(), nullptr, &reading->reader)) ||
      !CodecsAllowed(reading->reader.Get())) {
    return false;
  }
  // No output type is asked for, so the reader gives each sample as the file holds it and
  // makes no decoder.
  IMFSourceReader* reader = reading->reader.Get();
  if (FAILED(reader->SetStreamSelection(static_cast<DWORD>(MF_SOURCE_READER_ALL_STREAMS),
                                        FALSE))) {
    return false;
  }
  for (DWORD i = 0;; i++) {
    ComPtr<IMFMediaType> type;
    GUID major = GUID_NULL;
    if (reader->GetNativeMediaType(i, 0, &type) == MF_E_INVALIDSTREAMNUMBER) break;
    if (!type || FAILED(type->GetGUID(MF_MT_MAJOR_TYPE, &major))) return false;
    if (major != MFMediaType_Video) continue;
    if (FAILED(reader->SetStreamSelection(i, TRUE))) return false;
    reading->left.insert(i);
  }
  reading_ = std::move(reading);
  return true;
}

SizeCheck::Said SizeCheck::Go(std::chrono::milliseconds time) {
  if (!reading_) return Said::kTooLarge;
  Reading& r = *reading_;
  const auto until = std::chrono::steady_clock::now() + time;
  while (!r.left.empty()) {
    DWORD from = 0;
    DWORD flags = 0;
    ComPtr<IMFSample> sample;
    const HRESULT hr =
        r.reader->ReadSample(static_cast<DWORD>(MF_SOURCE_READER_ANY_STREAM), 0, &from, &flags,
                             nullptr, &sample);
    if (FAILED(hr) || (flags & MF_SOURCE_READERF_ERROR)) {
      // A file cut short plays as far as it goes; with no first picture there is nothing to.
      return r.seen.empty() ? Said::kTooLarge : Said::kAllowed;
    }
    if (sample) {
      ComPtr<IMFMediaType> type;
      GUID subtype = GUID_NULL;
      if (FAILED(r.reader->GetNativeMediaType(
              from, static_cast<DWORD>(MF_SOURCE_READER_CURRENT_TYPE_INDEX), &type)) ||
          !SampleAllowed(type.Get(), sample.Get()) ||
          ((flags & MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED) &&
           (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) ||
            !HeadersAllowed(type.Get(), subtype)))) {
        return Said::kTooLarge;
      }
      r.seen.insert(from);
      r.empty = 0;
    } else if (++r.empty > kMostReads) {
      return Said::kTooLarge;  // It could not be looked at.
    }
    // A stream with no picture at all is one with nothing to decode.
    if (flags & MF_SOURCE_READERF_ENDOFSTREAM) r.left.erase(from);
    if (std::chrono::steady_clock::now() >= until && !r.left.empty()) return Said::kMore;
  }
  return Said::kAllowed;
}

bool CodecsAllowed(const HeldVideo& video) {
  MediaThread media;
  SizeCheck check;
  if (!check.Open(video)) return false;
  while (true) {
    const SizeCheck::Said said = check.Go(kCheckTime);
    if (said != SizeCheck::Said::kMore) return said == SizeCheck::Said::kAllowed;
  }
}

bool SizeAllowed(UINT32 width, UINT32 height) {
  return PictureAllowed(width, height);
}

static Turns TurnsOf(IMFSourceReader* reader) {
  Turns out;
  ComPtr<IMFMediaType> native;
  if (FAILED(reader->GetNativeMediaType(
          static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM), 0,
          &native))) {
    return out;
  }
  const UINT32 degrees =
      MFGetAttributeUINT32(native.Get(), MF_MT_VIDEO_ROTATION, 0);
  out.turns = static_cast<int>((degrees / 90) % 4);
  MFGetAttributeSize(native.Get(), MF_MT_FRAME_SIZE, &out.width, &out.height);
  return out;
}

Turns TurnsOf(IMFByteStream* stream) {
  ComPtr<IMFSourceReader> reader;
  if (stream == nullptr ||
      FAILED(MFCreateSourceReaderFromByteStream(stream, nullptr, &reader))) {
    return Turns();
  }
  return TurnsOf(reader.Get());
}

void Turn(std::vector<uint8_t>* pixels, UINT* width, UINT* height, int turns) {
  if (turns == 0) return;
  const size_t w = *width;
  const size_t h = *height;
  const auto* from = reinterpret_cast<const uint32_t*>(pixels->data());
  std::vector<uint8_t> turned(pixels->size());
  auto* to = reinterpret_cast<uint32_t*>(turned.data());
  const size_t tw = turns == 2 ? w : h;
  for (size_t y = 0; y < h; y++) {
    for (size_t x = 0; x < w; x++) {
      size_t nx = x;
      size_t ny = y;
      if (turns == 1) {
        nx = h - 1 - y;
        ny = x;
      } else if (turns == 2) {
        nx = w - 1 - x;
        ny = h - 1 - y;
      } else {
        nx = y;
        ny = w - 1 - x;
      }
      to[ny * tw + nx] = from[y * w + x];
    }
  }
  pixels->swap(turned);
  if (turns != 2) std::swap(*width, *height);
}


namespace {

// Hears the source resolver (opening the file) and the asynchronous source reader
// (choosing streams, decoding), and lets the probe wait for each answer until its time is
// up. Media Foundation holds it as long as it may still call it.
class Answers : public IMFSourceReaderCallback, public IMFAsyncCallback {
 public:
  using Clock = std::chrono::steady_clock;

  // IUnknown
  STDMETHODIMP QueryInterface(REFIID riid, void** object) override {
    if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFSourceReaderCallback)) {
      *object = static_cast<IMFSourceReaderCallback*>(this);
    } else if (riid == __uuidof(IMFAsyncCallback)) {
      *object = static_cast<IMFAsyncCallback*>(this);
    } else {
      *object = nullptr;
      return E_NOINTERFACE;
    }
    AddRef();
    return S_OK;
  }
  STDMETHODIMP_(ULONG) AddRef() override { return ++refs_; }
  STDMETHODIMP_(ULONG) Release() override {
    const ULONG left = --refs_;
    if (left == 0) delete this;
    return left;
  }

  // IMFAsyncCallback: the source resolver is done (or gave up, once cancelled). A
  // source made once the probe gave up on it is shut down, on a thread of its own, away
  // from Media Foundation's call: nobody else would, and it would hold the file.
  STDMETHODIMP GetParameters(DWORD*, DWORD*) override { return E_NOTIMPL; }
  STDMETHODIMP Invoke(IMFAsyncResult* result) override {
    std::lock_guard<std::mutex> lock(mutex_);
    if (abandoned_) {
      try {
        std::thread([resolver = std::move(resolver_), result = ComPtr<IMFAsyncResult>(result),
                     stream = stream_] {
          MediaThread media;
          MF_OBJECT_TYPE type = MF_OBJECT_INVALID;
          ComPtr<IUnknown> made;
          const HRESULT ended =
              stream ? resolver->EndCreateObjectFromByteStream(result.Get(), &type, &made)
                     : resolver->EndCreateObjectFromURL(result.Get(), &type, &made);
          ComPtr<IMFMediaSource> source;
          if (SUCCEEDED(ended) && SUCCEEDED(made.As(&source))) source->Shutdown();
        }).detach();
      } catch (const std::system_error&) {
        // No thread to be had: the source stays with Media Foundation.
      }
      return S_OK;
    }
    resolved_ = result;
    changed_.notify_all();
    return S_OK;
  }

  // IMFSourceReaderCallback
  STDMETHODIMP OnReadSample(HRESULT status, DWORD, DWORD flags, LONGLONG,
                            IMFSample* sample) override {
    std::lock_guard<std::mutex> lock(mutex_);
    read_ = true;
    status_ = status;
    flags_ = flags;
    sample_ = sample;
    changed_.notify_all();
    return S_OK;
  }
  STDMETHODIMP OnFlush(DWORD) override {
    std::lock_guard<std::mutex> lock(mutex_);
    flushed_ = true;
    changed_.notify_all();
    return S_OK;
  }
  STDMETHODIMP OnEvent(DWORD, IMFMediaEvent*) override { return S_OK; }

  // Asks the resolver for the media source of the file at `path`, or of `stream` (which
  // `path` then names); false when it cannot start.
  bool Resolve(const std::wstring& path, IMFByteStream* stream,
               IMFSourceResolver* resolver) {
    const DWORD flags = MF_RESOLUTION_MEDIASOURCE | MF_RESOLUTION_READ;
    stream_ = stream != nullptr;
    resolver_ = resolver;
    return SUCCEEDED(
        stream == nullptr
            ? resolver->BeginCreateObjectFromURL(path.c_str(), flags, nullptr,
                                                 &cancel_, this, nullptr)
            : resolver->BeginCreateObjectFromByteStream(
                  stream, path.c_str(), flags, nullptr, &cancel_, this, nullptr));
  }

  // The media source, or nothing when it failed or did not come by `until`. Then the
  // opening is cancelled, and its answer waited for a little while: a source made
  // meanwhile is shut down, and so is one made later still (Invoke).
  ComPtr<IMFMediaSource> Resolved(IMFSourceResolver* resolver, Clock::time_point until) {
    ComPtr<IMFAsyncResult> result;
    bool late = false;
    {
      std::unique_lock<std::mutex> lock(mutex_);
      auto came = [this] { return resolved_ != nullptr; };
      if (!changed_.wait_until(lock, until, came)) {
        late = true;
        lock.unlock();
        resolver->CancelObjectCreation(cancel_.Get());
        lock.lock();
        if (!changed_.wait_for(lock, std::chrono::milliseconds(2000), came)) {
          // Invoke takes the resolver when the answer comes.
          abandoned_ = true;
          cancel_.Reset();
          return nullptr;
        }
      }
      // The answer, the cancel cookie (which holds this callback) and the resolver are
      // let go of here, or this would never be freed, nor what the answer holds.
      result = std::move(resolved_);
      cancel_.Reset();
      resolver_.Reset();
    }
    MF_OBJECT_TYPE type = MF_OBJECT_INVALID;
    ComPtr<IUnknown> made;
    ComPtr<IMFMediaSource> source;
    const HRESULT ended =
        stream_ ? resolver->EndCreateObjectFromByteStream(result.Get(), &type, &made)
                : resolver->EndCreateObjectFromURL(result.Get(), &type, &made);
    if (FAILED(ended) || FAILED(made.As(&source))) {
      return nullptr;
    }
    if (late) {
      source->Shutdown();
      return nullptr;
    }
    return source;
  }

  // Waits for the sample asked for: false when its time is up first.
  bool Read(Clock::time_point until, HRESULT* status, DWORD* flags,
            ComPtr<IMFSample>* sample) {
    std::unique_lock<std::mutex> lock(mutex_);
    if (!changed_.wait_until(lock, until, [this] { return read_; })) return false;
    read_ = false;
    *status = status_;
    *flags = flags_;
    *sample = std::move(sample_);
    return true;
  }

  // Waits for a flush to end, for at most `time`.
  void Flushed(std::chrono::milliseconds time) {
    std::unique_lock<std::mutex> lock(mutex_);
    changed_.wait_for(lock, time, [this] { return flushed_; });
  }

 private:
  std::atomic<ULONG> refs_{1};
  std::mutex mutex_;
  std::condition_variable changed_;
  ComPtr<IMFSourceResolver> resolver_;
  ComPtr<IUnknown> cancel_;
  ComPtr<IMFAsyncResult> resolved_;
  bool stream_ = false;
  bool abandoned_ = false;
  bool read_ = false;
  bool flushed_ = false;
  HRESULT status_ = S_OK;
  DWORD flags_ = 0;
  ComPtr<IMFSample> sample_;
};

// Shuts the media source down when the probe ends without a reader to do it.
struct SourceOwner {
  ComPtr<IMFMediaSource> source;
  ~SourceOwner() {
    if (source) source->Shutdown();
  }
};

// The asynchronous source reader, with a read pending or not: one still pending when the
// probe ends is cancelled (flushed) before the reader is let go of, and the reader shuts
// its media source down.
struct ReaderOwner {
  ComPtr<IMFSourceReader> reader;
  Answers* answers = nullptr;
  bool pending = false;
  ~ReaderOwner() {
    if (reader && pending) {
      reader->Flush(static_cast<DWORD>(MF_SOURCE_READER_ALL_STREAMS));
      answers->Flushed(std::chrono::milliseconds(2000));
    }
  }
};

// Reads the next sample of the stream `video`, waiting for it until `until`: false when none
// comes by then, the stream ends or it fails.
bool NextSample(ReaderOwner* owner, DWORD video, Answers::Clock::time_point until,
                ComPtr<IMFSample>* sample) {
  sample->Reset();
  for (int i = 0; i < kMostReads && !*sample; i++) {
    if (FAILED(owner->reader->ReadSample(video, 0, nullptr, nullptr, nullptr, nullptr))) {
      return false;
    }
    owner->pending = true;
    HRESULT status = S_OK;
    DWORD flags = 0;
    if (!owner->answers->Read(until, &status, &flags, sample)) return false;
    owner->pending = false;
    if (FAILED(status) || (flags & MF_SOURCE_READERF_ENDOFSTREAM) ||
        (flags & MF_SOURCE_READERF_ERROR)) {
      return false;
    }
  }
  return *sample != nullptr;
}

// How many of a video's compressed pictures are looked at before its first is decoded: a
// decoder takes several before it gives one.
constexpr int kLookedAt = 64;

// The first picture of the file at `path`, or of `stream`, by `until`. A file that cannot be
// gone back in (a WebM recorded live, say, with no index) is read again from the start through
// `again`; `looked`, when its pictures were looked at already.
bool ProbeAny(const std::wstring& path, IMFByteStream* stream, int max_width, Probe* out,
              Answers::Clock::time_point until,
              const std::function<bool(IMFByteStream**)>& again, bool looked = false) {
  MediaThread media;
  ComPtr<Answers> answers;
  answers.Attach(new Answers());
  ComPtr<IMFSourceResolver> resolver;
  if (FAILED(MFCreateSourceResolver(&resolver)) ||
      !answers->Resolve(path, stream, resolver.Get())) {
    return false;
  }
  SourceOwner source;
  source.source = answers->Resolved(resolver.Get(), until);
  if (!source.source) return false;
  ComPtr<IMFAttributes> attrs;
  ReaderOwner owner;
  owner.answers = answers.Get();
  if (FAILED(MFCreateAttributes(&attrs, 2)) ||
      FAILED(attrs->SetUINT32(MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, TRUE)) ||
      FAILED(attrs->SetUnknown(MF_SOURCE_READER_ASYNC_CALLBACK,
                               static_cast<IMFSourceReaderCallback*>(answers.Get()))) ||
      FAILED(MFCreateSourceReaderFromMediaSource(source.source.Get(), attrs.Get(),
                                                 &owner.reader))) {
    return false;
  }
  // The reader shuts the source down now.
  source.source.Reset();
  IMFSourceReader* reader = owner.reader.Get();
  // A codec the chat does not offer is not decoded at all, not even its first picture.
  if (!CodecsAllowed(reader)) return false;
  const DWORD video = static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM);
  reader->SetStreamSelection(
      static_cast<DWORD>(MF_SOURCE_READER_ALL_STREAMS), FALSE);
  reader->SetStreamSelection(video, TRUE);
  // The first pictures still compressed, as the reader gives them before an output type is
  // asked for: they can say a larger size than the file's index does (audits 22-Dec, 23-Dec).
  // Then from the start again, to decode the first.
  ComPtr<IMFSample> sample;
  if (!looked) {
    ComPtr<IMFMediaType> native;
    if (FAILED(reader->GetNativeMediaType(video, 0, &native))) return false;
    for (int i = 0; i < kLookedAt; i++) {
      if (!NextSample(&owner, video, until, &sample)) {
        // No more of them, but not for want of time.
        if (i == 0 || owner.pending) return false;
        break;
      }
      if (!SampleAllowed(native.Get(), sample.Get())) return false;
    }
    PROPVARIANT start;
    PropVariantInit(&start);
    start.vt = VT_I8;
    if (FAILED(reader->SetCurrentPosition(GUID_NULL, start))) {
      ComPtr<IMFByteStream> fresh;
      return again && again(&fresh) &&
             ProbeAny(path, fresh.Get(), max_width, out, until, again, true);
    }
  }
  ComPtr<IMFMediaType> wanted;
  if (FAILED(MFCreateMediaType(&wanted)) ||
      FAILED(wanted->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video)) ||
      FAILED(wanted->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_RGB32)) ||
      FAILED(reader->SetCurrentMediaType(video, nullptr, wanted.Get()))) {
    return false;
  }
  ComPtr<IMFMediaType> current;
  UINT32 width = 0;
  UINT32 height = 0;
  if (FAILED(reader->GetCurrentMediaType(video, &current)) ||
      FAILED(MFGetAttributeSize(current.Get(), MF_MT_FRAME_SIZE, &width,
                                &height)) ||
      !SizeAllowed(width, height)) {
    return false;
  }
  // Rows go from the top when the stride is positive, from the bottom otherwise.
  const LONG stride = static_cast<LONG>(
      MFGetAttributeUINT32(current.Get(), MF_MT_DEFAULT_STRIDE, width * 4));
  if (!NextSample(&owner, video, until, &sample)) return false;
  ComPtr<IMFMediaBuffer> buffer;
  if (FAILED(sample->ConvertToContiguousBuffer(&buffer))) {
    return false;
  }
  BYTE* data = nullptr;
  DWORD length = 0;
  if (FAILED(buffer->Lock(&data, nullptr, &length))) return false;
  // In 64 bits: the size and stride come from the file, and a negative stride must not
  // turn into a huge unsigned offset.
  const int64_t rows = height;
  const int64_t row = static_cast<int64_t>(width) * 4;
  const int64_t step = stride == 0 ? row : stride;
  const int64_t span = (step < 0 ? -step : step) * (rows - 1) + row;
  const bool fits = (step < 0 ? -step : step) >= row &&
                    span <= static_cast<int64_t>(length);
  std::vector<uint8_t> pixels(static_cast<size_t>(row * rows));
  if (fits) {
    const BYTE* first = step > 0 ? data : data + (rows - 1) * -step;
    for (int64_t y = 0; y < rows; y++) {
      memcpy(pixels.data() + y * row, first + y * step,
             static_cast<size_t>(row));
    }
  }
  buffer->Unlock();
  if (fits) Turn(&pixels, &width, &height, TurnsOf(reader).turns);
  if (!fits || !EncodeJpeg(pixels, width, height, max_width, &out->jpeg)) {
    return false;
  }
  out->width = static_cast<int>(width);
  out->height = static_cast<int>(height);
  PROPVARIANT duration;
  PropVariantInit(&duration);
  if (SUCCEEDED(reader->GetPresentationAttribute(
          static_cast<DWORD>(MF_SOURCE_READER_MEDIASOURCE), MF_PD_DURATION,
          &duration))) {
    out->duration_ms = static_cast<int64_t>(duration.uhVal.QuadPart / 10000);
  }
  PropVariantClear(&duration);
  return true;
}


}  // namespace

namespace {

// An IStream over a file handle of its own (a duplicate of the one checked), reading at a
// position of its own; Media Foundation makes a byte stream of it. Reads may come from
// Media Foundation's threads, so they take turns.
class HandleStream final : public IStream {
 public:
  HandleStream(HANDLE file, std::wstring name) : file_(file), name_(std::move(name)) {}

  HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** object) override {
    if (object == nullptr) return E_POINTER;
    if (riid == __uuidof(IUnknown) || riid == __uuidof(IStream) ||
        riid == __uuidof(ISequentialStream)) {
      *object = static_cast<IStream*>(this);
      AddRef();
      return S_OK;
    }
    *object = nullptr;
    return E_NOINTERFACE;
  }
  ULONG STDMETHODCALLTYPE AddRef() override { return ++refs_; }
  ULONG STDMETHODCALLTYPE Release() override {
    const ULONG left = --refs_;
    if (left == 0) delete this;
    return left;
  }

  HRESULT STDMETHODCALLTYPE Read(void* into, ULONG size, ULONG* read) override {
    std::lock_guard<std::mutex> lock(mutex_);
    OVERLAPPED at = {};
    at.Offset = static_cast<DWORD>(position_ & 0xFFFFFFFF);
    at.OffsetHigh = static_cast<DWORD>(position_ >> 32);
    DWORD got = 0;
    if (!ReadFile(file_, into, size, &got, &at) &&
        GetLastError() != ERROR_HANDLE_EOF) {
      if (read != nullptr) *read = 0;
      return HRESULT_FROM_WIN32(GetLastError());
    }
    position_ += got;
    if (read != nullptr) *read = got;
    return got < size ? S_FALSE : S_OK;
  }
  HRESULT STDMETHODCALLTYPE Write(const void*, ULONG, ULONG*) override {
    return STG_E_ACCESSDENIED;
  }
  HRESULT STDMETHODCALLTYPE Seek(LARGE_INTEGER move, DWORD origin,
                                 ULARGE_INTEGER* now) override {
    std::lock_guard<std::mutex> lock(mutex_);
    int64_t base = 0;
    if (origin == STREAM_SEEK_CUR) {
      base = static_cast<int64_t>(position_);
    } else if (origin == STREAM_SEEK_END) {
      LARGE_INTEGER size;
      if (!GetFileSizeEx(file_, &size)) return HRESULT_FROM_WIN32(GetLastError());
      base = size.QuadPart;
    } else if (origin != STREAM_SEEK_SET) {
      return STG_E_INVALIDFUNCTION;
    }
    const int64_t to = base + move.QuadPart;
    if (to < 0) return STG_E_INVALIDFUNCTION;
    position_ = static_cast<uint64_t>(to);
    if (now != nullptr) now->QuadPart = position_;
    return S_OK;
  }
  HRESULT STDMETHODCALLTYPE SetSize(ULARGE_INTEGER) override { return STG_E_ACCESSDENIED; }
  HRESULT STDMETHODCALLTYPE CopyTo(IStream*, ULARGE_INTEGER, ULARGE_INTEGER*,
                                   ULARGE_INTEGER*) override {
    return E_NOTIMPL;
  }
  HRESULT STDMETHODCALLTYPE Commit(DWORD) override { return S_OK; }
  HRESULT STDMETHODCALLTYPE Revert() override { return E_NOTIMPL; }
  HRESULT STDMETHODCALLTYPE LockRegion(ULARGE_INTEGER, ULARGE_INTEGER, DWORD) override {
    return STG_E_INVALIDFUNCTION;
  }
  HRESULT STDMETHODCALLTYPE UnlockRegion(ULARGE_INTEGER, ULARGE_INTEGER, DWORD) override {
    return STG_E_INVALIDFUNCTION;
  }
  HRESULT STDMETHODCALLTYPE Stat(STATSTG* stat, DWORD flags) override {
    if (stat == nullptr) return E_POINTER;
    *stat = {};
    LARGE_INTEGER size;
    if (!GetFileSizeEx(file_, &size)) return HRESULT_FROM_WIN32(GetLastError());
    stat->type = STGTY_STREAM;
    stat->cbSize.QuadPart = static_cast<ULONGLONG>(size.QuadPart);
    stat->grfMode = STGM_READ | STGM_SHARE_DENY_NONE;
    if ((flags & STATFLAG_NONAME) == 0) {
      const size_t bytes = (name_.size() + 1) * sizeof(wchar_t);
      stat->pwcsName = static_cast<LPOLESTR>(CoTaskMemAlloc(bytes));
      if (stat->pwcsName == nullptr) return E_OUTOFMEMORY;
      std::memcpy(stat->pwcsName, name_.c_str(), bytes);
    }
    return S_OK;
  }
  HRESULT STDMETHODCALLTYPE Clone(IStream**) override { return E_NOTIMPL; }

 private:
  ~HandleStream() { CloseHandle(file_); }

  std::atomic<ULONG> refs_{1};
  std::mutex mutex_;
  const HANDLE file_;
  const std::wstring name_;
  uint64_t position_ = 0;
};

}  // namespace

HeldVideo::~HeldVideo() {
  if (file_ != INVALID_HANDLE_VALUE) CloseHandle(file_);
}

bool HeldVideo::Hold(const std::wstring& path, const std::vector<Head>& heads) {
  if (file_ != INVALID_HANDLE_VALUE) return false;
  // Shared every way, as a player opens a file: the user's own applications may still
  // write, move or delete it. Without FILE_FLAG_BACKUP_SEMANTICS a folder does not open.
  HANDLE file = CreateFileW(path.c_str(), GENERIC_READ,
                            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                            nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
  if (file == INVALID_HANDLE_VALUE) return false;
  uint8_t head[kHeadBytes] = {};
  DWORD read = 0;
  OVERLAPPED start = {};
  if (GetFileType(file) != FILE_TYPE_DISK ||
      !ReadFile(file, head, static_cast<DWORD>(sizeof head), &read, &start) ||
      !HeadMatches(heads, head, read)) {
    CloseHandle(file);
    return false;
  }
  file_ = file;
  name_ = path;
  return true;
}

bool HeldVideo::NewStream(IMFByteStream** out) const {
  *out = nullptr;
  if (file_ == INVALID_HANDLE_VALUE) return false;
  HANDLE own = nullptr;
  if (!DuplicateHandle(GetCurrentProcess(), file_, GetCurrentProcess(), &own, 0, FALSE,
                       DUPLICATE_SAME_ACCESS)) {
    return false;
  }
  ComPtr<IStream> stream;
  stream.Attach(new HandleStream(own, name_));
  return SUCCEEDED(MFCreateMFByteStreamOnStream(stream.Get(), out));
}

bool ProbeHeld(const HeldVideo& video, int max_width, Probe* out,
               std::chrono::milliseconds time) {
  const auto until = Answers::Clock::now() + time;
  auto again = [&video](IMFByteStream** fresh) { return video.NewStream(fresh); };
  ComPtr<IMFByteStream> stream;
  return again(&stream) &&
         ProbeAny(video.name(), stream.Get(), max_width, out, until, again);
}

bool ProbeVideo(const std::wstring& path, int max_width, Probe* out,
                std::chrono::milliseconds time) {
  // Opened by its path again.
  auto again = [](IMFByteStream** fresh) {
    *fresh = nullptr;
    return true;
  };
  return ProbeAny(path, nullptr, max_width, out, Answers::Clock::now() + time, again);
}

bool ProbeVideoStream(IMFByteStream* stream, const std::wstring& name,
                      int max_width, Probe* out, std::chrono::milliseconds time) {
  return ProbeAny(name, stream, max_width, out, Answers::Clock::now() + time, nullptr);
}

}  // namespace fogata_video
