import AVFoundation
import Foundation
import UniformTypeIdentifiers

/// One way a video may begin, as the application says for its name (`videoHeads` in
/// lib/fogata_video.dart): `bytes` where `mask` has bits set, anything elsewhere.
struct VideoHead {
  let bytes: [UInt8]
  let mask: [UInt8]

  /// The most bytes of a file's start that are read to check it.
  static let most = 16

  /// Whether `start`, a file's first bytes, is one of `heads`. None is a match for no head
  /// at all, nor for a head longer than what was read.
  static func matches(_ heads: [VideoHead], _ start: [UInt8]) -> Bool {
    heads.contains { head in
      !head.bytes.isEmpty && head.mask.count == head.bytes.count
        && head.bytes.count <= start.count && head.bytes.count <= most
        && head.bytes.indices.allSatisfy {
          start[$0] & head.mask[$0] == head.bytes[$0] & head.mask[$0]
        }
    }
  }
}

/// The largest picture played: 8K (7680 by 4320 pixels), no side longer than 8192. A video
/// can claim far more (and a size that is not a number is refused too).
func pictureSizeAllowed(width: Double, height: Double) -> Bool {
  width > 0 && height > 0 && width <= 8192 && height <= 8192 && width * height <= 7680 * 4320
}

/// Whether every track of `asset` (its tracks loaded) is in a codec the chat offers: VP8, VP9, AV1, H.264, H.265, MPEG-4 Part 2 or Motion JPEG pictures; AAC, MP3, Opus or PCM
/// sound. As on Linux and Windows, no other decoder of the system reads a received file:
/// decoders are the most error-prone code it reaches. Other kinds of track are not decoded.
/// Pictures the file says are larger than may be shown are not either: refused before any
/// decoder makes room for one (audit 21-Dec, NA205). So are those whose own stream says so
/// in the headers the file keeps apart, whatever the file's index says (audit 22-Dec); what
/// the pictures say themselves is SizeCheck's.
func codecsAllowed(_ asset: AVAsset) -> Bool {
  let pictures: Set<FourCharCode> = [
    kCMVideoCodecType_VP9, fourcc("vp08"), fourcc("av01"), kCMVideoCodecType_H264,
    kCMVideoCodecType_HEVC, fourcc("hev1"), kCMVideoCodecType_MPEG4Video,
    kCMVideoCodecType_JPEG, kCMVideoCodecType_JPEG_OpenDML,
  ]
  let audio: Set<FourCharCode> = [
    kAudioFormatMPEG4AAC, kAudioFormatMPEG4AAC_HE, kAudioFormatMPEG4AAC_HE_V2,
    kAudioFormatMPEGLayer3, kAudioFormatOpus, kAudioFormatLinearPCM,
  ]
  let tracks = asset.tracks
  guard !tracks.isEmpty else { return false }
  for track in tracks {
    let allowed: Set<FourCharCode>
    switch track.mediaType {
    case .video: allowed = pictures
    case .audio: allowed = audio
    default: continue
    }
    for description in track.formatDescriptions {
      let subtype = CMFormatDescriptionGetMediaSubType(description as! CMFormatDescription)
      if !allowed.contains(subtype) { return false }
      if track.mediaType == .video {
        let size = CMVideoFormatDescriptionGetDimensions(description as! CMFormatDescription)
        if !pictureSizeAllowed(width: Double(size.width), height: Double(size.height)) {
          return false
        }
        if !headersAllowed(description as! CMFormatDescription) { return false }
      }
    }
  }
  return true
}

/// What a track keeps for its decoder, by the box it is in (avcC, hvcC, av1C, esds...).
private func decoderBoxes(_ description: CMFormatDescription) -> [Data] {
  let boxes = CMFormatDescriptionGetExtension(
    description, extensionKey: kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms)
  guard let boxes = boxes as? [String: Any] else { return [] }
  // One of a kind, or a list of them.
  return ["avcC", "hvcC", "av1C", "esds"].flatMap { name -> [Data] in
    if let one = boxes[name] as? Data { return [one] }
    return boxes[name] as? [Data] ?? []
  }
}

/// Whether those headers say no picture larger than may be shown.
private func headersAllowed(_ description: CMFormatDescription) -> Bool {
  let codec = CMFormatDescriptionGetMediaSubType(description)
  return decoderBoxes(description).allSatisfy { box in
    [UInt8](box).withUnsafeBufferPointer {
      fogata_video_config_allowed(codec, $0.baseAddress, $0.count)
    }
  }
}

/// The size every compressed picture of a video says, read from the file one after the other:
/// VP9 gives its size only there, and H.264 and H.265 may give another in any of them, which a
/// decoder makes room for (audits 22-Dec, 23-Dec). Reading them is many times faster than
/// playing them. Used on one thread at a time.
final class SizeCheck {
  enum Said {
    /// None is larger than may be shown.
    case allowed
    /// One is, or cannot be read.
    case tooLarge
    /// None so far, and there are more.
    case more
  }

  private let video: OpenedVideo
  /// Holds the tracks the cursors go through.
  private let asset: AVAsset
  private var tracks: [AVAssetTrack]
  private var cursor: AVSampleCursor?
  private var first = true
  /// What the last sample was described by, and what that says of its decoder.
  private var described: CMFormatDescription?
  private var codec: FourCharCode = 0
  private var config: [UInt8] = []

  init(_ asset: AVAsset, of video: OpenedVideo) {
    self.asset = asset
    self.video = video
    tracks = asset.tracks(withMediaType: .video)
  }

  /// Goes on with the pictures not looked at yet, until `deadline`.
  func go(until deadline: DispatchTime = .distantFuture) -> Said {
    var looked = 0
    while true {
      if cursor == nil {
        guard let track = tracks.first else { return .allowed }
        // Every kind of file AVFoundation opens has them (MP4, QuickTime, AVI); one that did
        // not could not be checked. A track with no sample has nothing to decode.
        guard track.canProvideSampleCursors else { return .tooLarge }
        cursor = track.makeSampleCursorAtFirstSampleInDecodeOrder()
        first = true
        if cursor == nil {
          tracks.removeFirst()
          continue
        }
      }
      looked += 1
      if looked % 64 == 0 && DispatchTime.now() >= deadline { return .more }
      guard let cursor = cursor, allowed(cursor) else { return .tooLarge }
      first = false
      if cursor.stepInDecodeOrder(byCount: 1) != 1 {
        self.cursor = nil
        tracks.removeFirst()
      }
    }
  }

  private func allowed(_ cursor: AVSampleCursor) -> Bool {
    let place = cursor.currentSampleStorageRange
    // Empty: nothing to decode.
    if place.length == 0 { return true }
    // Past the end of a file cut short: it is not there to decode either. With no first
    // picture there is nothing to show.
    if !video.holds(at: place.offset, count: place.length) { return !first }
    let description = cursor.copyCurrentSampleFormatDescription()
    if described == nil || !CFEqual(described, description) {
      described = description
      codec = CMFormatDescriptionGetMediaSubType(description)
      config = [UInt8](decoderBoxes(description).first ?? Data())
    }
    return video.sampleAllowed(
      codec: codec, config: config, at: place.offset, count: place.length)
  }
}

/// A four-character code from its text.
func fourcc(_ text: String) -> FourCharCode {
  text.utf8.reduce(0) { ($0 << 8) | FourCharCode($1) }
}

/// A video file opened once, its first bytes checked, that AVFoundation then reads through
/// this (a resource loader for an address of its own) from that same open file: whatever is
/// at its path later, it is never read.
final class OpenedVideo: NSObject, AVAssetResourceLoaderDelegate {
  private let fd: Int32
  private let length: Int64
  private let type: String
  /// Where AVFoundation asks for the bytes; each answer is read apart ([serve]).
  let queue = DispatchQueue(label: "fogata.video.loader")

  /// The address AVFoundation is given: ours, with the file's own extension, which says its
  /// kind.
  let url: URL

  /// Opens the regular file at `path`, read only, if it begins as one of `heads`; nil
  /// otherwise (and nothing kept open). A pipe or a device is not read at all: opening it
  /// does not wait for a writer.
  init?(path: String, heads: [VideoHead]) {
    let fd = open(path, O_RDONLY | O_CLOEXEC | O_NOCTTY | O_NONBLOCK)
    if fd < 0 { return nil }
    var info = stat()
    var head = [UInt8](repeating: 0, count: VideoHead.most)
    var got = -1
    if fstat(fd, &info) == 0, info.st_mode & S_IFMT == S_IFREG, fcntl(fd, F_SETFL, 0) == 0 {
      repeat {
        got = head.withUnsafeMutableBytes { pread(fd, $0.baseAddress, $0.count, 0) }
      } while got < 0 && errno == EINTR
    }
    guard got >= 0, VideoHead.matches(heads, Array(head.prefix(got))) else {
      close(fd)
      return nil
    }
    self.fd = fd
    length = Int64(info.st_size)
    let ext = (path as NSString).pathExtension.lowercased()
    type = UTType(filenameExtension: ext)?.identifier ?? UTType.movie.identifier
    url = URL(string: "fogata-video://file/video.\(ext.isEmpty ? "mp4" : ext)")!
    super.init()
  }

  deinit {
    close(fd)
  }

  /// An asset that reads this file, following no reference it holds to other files or to
  /// addresses on the network. The asset holds this only weakly: whoever reads it keeps
  /// this as long as the asset.
  func asset() -> AVURLAsset {
    let asset = AVURLAsset(
      url: url,
      options: [
        AVURLAssetReferenceRestrictionsKey: AVAssetReferenceRestrictions.forbidAll.rawValue
      ])
    asset.resourceLoader.setDelegate(self, queue: queue)
    return asset
  }

  func resourceLoader(
    _ resourceLoader: AVAssetResourceLoader,
    shouldWaitForLoadingOfRequestedResource request: AVAssetResourceLoadingRequest
  ) -> Bool {
    guard request.request.url == url else { return false }
    if let info = request.contentInformationRequest {
      info.contentType = type
      info.contentLength = length
      info.isByteRangeAccessSupported = true
    }
    guard let data = request.dataRequest else {
      request.finishLoading()
      return true
    }
    serve(Loading(request, data))
    return true
  }

  /// Whether the file has `count` bytes from `offset`.
  func holds(at offset: Int64, count: Int64) -> Bool {
    offset >= 0 && count >= 0 && count <= length && offset <= length - count
  }

  /// Whether the compressed picture of `count` bytes at `offset` says no size larger than may
  /// be shown; `config` is what its track keeps for the decoder.
  func sampleAllowed(codec: FourCharCode, config: [UInt8], at offset: Int64, count: Int64)
    -> Bool
  {
    config.withUnsafeBufferPointer {
      fogata_video_sample_allowed(codec, $0.baseAddress, $0.count, fd, offset, count)
    }
  }

  /// The most bytes one answer gives: AVFoundation asks again for what it still wants, as
  /// it plays, so a whole video (or what it asks for "to the end") never sits in memory.
  static var most = 2 * 1024 * 1024

  /// Answers `request` on a queue of its own, apart from the others: one that waits on a
  /// slow file holds up no other, and a cancelled one stops at its next piece.
  func serve(_ request: VideoLoading) {
    DispatchQueue(label: "fogata.video.read").async { [self] in answer(request) }
  }

  /// Hands up to [most] bytes from where `request` is to it, a piece at a time, then ends
  /// it; with an error when the file cannot be read, or is shorter than it was.
  func answer(_ request: VideoLoading) {
    let from = request.currentOffset
    var end = request.toEnd ? length : request.requestedOffset + Int64(request.requestedLength)
    end = min(end, length, from + Int64(OpenedVideo.most))
    let piece = 256 * 1024
    var buffer = [UInt8](repeating: 0, count: piece)
    var at = from
    while at < end {
      if request.isCancelled { return }
      let want = Int(min(Int64(piece), end - at))
      let got = buffer.withUnsafeMutableBytes { pread(fd, $0.baseAddress, want, off_t(at)) }
      if got < 0 {
        if errno == EINTR { continue }
        request.finish(NSError(domain: NSPOSIXErrorDomain, code: Int(errno)))
        return
      }
      // The file is shorter than it was: what is not there is not made up.
      if got == 0 {
        request.finish(NSError(domain: NSPOSIXErrorDomain, code: Int(EIO)))
        return
      }
      request.respond(with: Data(buffer[0..<got]))
      at += Int64(got)
    }
    if !request.isCancelled { request.finish(nil) }
  }
}

/// What the loader answers: one of AVFoundation's requests for bytes, or a test's own.
protocol VideoLoading: AnyObject {
  var isCancelled: Bool { get }
  /// Where the next bytes go from.
  var currentOffset: Int64 { get }
  var requestedOffset: Int64 { get }
  var requestedLength: Int { get }
  /// Asked for all there is from its offset on.
  var toEnd: Bool { get }
  func respond(with data: Data)
  /// Ends it, with an error or none.
  func finish(_ error: Error?)
}

/// AVFoundation's request as a [VideoLoading].
final class Loading: VideoLoading {
  private let request: AVAssetResourceLoadingRequest
  private let data: AVAssetResourceLoadingDataRequest

  init(_ request: AVAssetResourceLoadingRequest, _ data: AVAssetResourceLoadingDataRequest) {
    self.request = request
    self.data = data
  }

  var isCancelled: Bool { request.isCancelled }
  var currentOffset: Int64 { data.currentOffset }
  var requestedOffset: Int64 { data.requestedOffset }
  var requestedLength: Int { data.requestedLength }
  var toEnd: Bool { data.requestsAllDataToEndOfResource }
  func respond(with bytes: Data) { data.respond(with: bytes) }
  func finish(_ error: Error?) {
    if let error = error {
      request.finishLoading(with: error)
    } else {
      request.finishLoading()
    }
  }
}
