import AVFoundation
import AppKit
import CoreAudio
import FlutterMacOS

/// Videos on macOS with AVFoundation: a video's first picture and length, and players that
/// draw into Flutter textures.
public class FogataVideoPlugin: NSObject, FlutterPlugin {
  private let textures: FlutterTextureRegistry
  private var players: [Int64: VideoPlayer] = [:]

  init(textures: FlutterTextureRegistry) {
    self.textures = textures
  }

  public static func register(with registrar: FlutterPluginRegistrar) {
    let channel = FlutterMethodChannel(
      name: "fogata/video", binaryMessenger: registrar.messenger)
    let plugin = FogataVideoPlugin(textures: registrar.textures)
    registrar.addMethodCallDelegate(plugin, channel: channel)
  }

  public func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    let args = call.arguments as? [String: Any] ?? [:]
    switch call.method {
    case "probe":
      guard let path = args["path"] as? String else {
        result(FlutterError(code: "args", message: "no path", details: nil))
        return
      }
      let maxWidth = args["maxWidth"] as? Int ?? 480
      // At most a few at once, whoever asks: one more is answered at once as unread.
      guard FogataVideoPlugin.probesRunning < FogataVideoPlugin.probesAtOnce,
        FogataVideoPlugin.inFlight < FogataVideoPlugin.mostInFlight
      else {
        result(nil)
        return
      }
      FogataVideoPlugin.probesRunning += 1
      FogataVideoPlugin.inFlight += 1
      // Answered once, on the main thread: by the reading, or as unread once it is far past
      // its time (a read the system never gives back would otherwise hold its place).
      var answered = false
      let answer = { (probe: [String: Any]?) in
        guard !answered else { return }
        answered = true
        FogataVideoPlugin.probesRunning -= 1
        result(probe)
      }
      let heads = FogataVideoPlugin.heads(args["heads"])
      DispatchQueue.global(qos: .userInitiated).async {
        let probe = FogataVideoPlugin.probe(path: path, heads: heads, maxWidth: maxWidth)
        DispatchQueue.main.async {
          FogataVideoPlugin.inFlight -= 1
          answer(probe)
        }
      }
      DispatchQueue.main.asyncAfter(deadline: .now() + FogataVideoPlugin.probeTime + .seconds(5)) {
        answer(nil)
      }
    case "open":
      guard let path = args["path"] as? String else {
        result(FlutterError(code: "args", message: "no path", details: nil))
        return
      }
      let heads = FogataVideoPlugin.heads(args["heads"])
      let output = args["output"] as? String
      // Files that never open (on a network share that hangs) each hold a thread: past so
      // many, no more is tried.
      guard FogataVideoPlugin.inFlight < FogataVideoPlugin.mostInFlight else {
        result(nil)
        return
      }
      FogataVideoPlugin.inFlight += 1
      // The file is opened and checked away from the main thread, which a file that is
      // slow to open (on a network share) would otherwise hold up. Not the kind of video
      // its name says, or not there: no player.
      let deadline = DispatchTime.now() + FogataVideoPlugin.probeTime
      // Answered as no player once far past its time: opening the file can itself hang
      // (audit 21-Dec, NA211). On the main thread only.
      var answered = false
      DispatchQueue.main.asyncAfter(deadline: deadline + .seconds(3)) {
        if answered { return }
        answered = true
        result(nil)
      }
      DispatchQueue.global(qos: .userInitiated).async {
        var opened = OpenedVideo(path: path, heads: heads)
        // A codec the chat does not offer, or pictures too large: no player. Its tracks are read here, away from
        // the main thread, within the time a reading gets.
        var item: AVPlayerItem?
        var check: SizeCheck?
        if let video = opened {
          item = FogataVideoPlugin.playable(video, by: deadline, check: &check)
          if item == nil { opened = nil }
        }
        DispatchQueue.main.async { [self] in
          FogataVideoPlugin.inFlight -= 1
          if answered { return }
          answered = true
          guard let opened = opened, let item = item else {
            result(nil)
            return
          }
          let player = VideoPlayer(video: opened, item: item, textures: textures)
          // The output chosen in the application's settings, by its Core Audio id; the
          // system's default when there is none or no such output is connected.
          if let output = output, FogataVideoPlugin.outputConnected(uid: output) {
            player.player.audioOutputDeviceUniqueID = output
          }
          let id = textures.register(player)
          player.textureId = id
          players[id] = player
          player.start()
          if let check = check { player.goOn(check) }
          result(id)
        }
      }
    default:
      guard let id = (args["id"] as? NSNumber)?.int64Value, let player = players[id] else {
        result(FlutterError(code: "player", message: "no such player", details: nil))
        return
      }
      switch call.method {
      case "play":
        player.play()
      case "pause":
        player.player.pause()
      case "seek":
        player.seek(ms: args["ms"] as? Int ?? 0)
      case "volume":
        player.player.volume = Float(args["volume"] as? Double ?? 1)
      case "state":
        result(player.state())
        return
      case "close":
        player.stop()
        textures.unregisterTexture(id)
        players[id] = nil
      default:
        result(FlutterMethodNotImplemented)
        return
      }
      result(nil)
    }
  }

  /// Whether Core Audio has a device with this unique id now.
  static func outputConnected(uid: String) -> Bool {
    var address = AudioObjectPropertyAddress(
      mSelector: kAudioHardwarePropertyTranslateUIDToDevice,
      mScope: kAudioObjectPropertyScopeGlobal,
      mElement: kAudioObjectPropertyElementMain)
    var name = uid as CFString
    var device = AudioDeviceID(kAudioObjectUnknown)
    var size = UInt32(MemoryLayout<AudioDeviceID>.size)
    let status = withUnsafeMutablePointer(to: &name) { qualifier in
      AudioObjectGetPropertyData(
        AudioObjectID(kAudioObjectSystemObject), &address,
        UInt32(MemoryLayout<CFString>.size), qualifier, &size, &device)
    }
    return status == noErr && device != kAudioObjectUnknown
  }

  /// The heads the application gives for a video (see OpenedVideo.swift): a list of maps
  /// of "bytes" and "mask". None when they are missing or not of that shape.
  static func heads(_ value: Any?) -> [VideoHead] {
    guard let list = value as? [Any] else { return [] }
    return list.compactMap { item in
      guard let map = item as? [String: Any],
        let bytes = map["bytes"] as? FlutterStandardTypedData,
        let mask = map["mask"] as? FlutterStandardTypedData
      else { return nil }
      return VideoHead(bytes: [UInt8](bytes.data), mask: [UInt8](mask.data))
    }
  }

  /// Readings of a video's first picture running now, and the most at once; on the main
  /// thread only.
  static var probesRunning = 0
  static let probesAtOnce = 2

  /// Openings and readings whose thread has not come back yet, answered or not, and the
  /// most there may be; on the main thread only.
  static var inFlight = 0
  static let mostInFlight = 8

  /// How long a video's first picture is waited for, from the start of its reading (the
  /// file's tracks too), before the reading is cancelled.
  static let probeTime: DispatchTimeInterval = .seconds(10)

  /// How long the sizes its pictures say are looked at before a video plays: all of them, but
  /// for a very long one or on a slow disk.
  static let checkTime: DispatchTimeInterval = .seconds(2)

  /// Loads `keys` of `value` apart, waiting no later than `deadline`: whether they loaded.
  /// Reading a file's header can itself hang (on a network share that stopped answering,
  /// say); then the loading is cancelled and its thread let go of.
  static func loaded(
    _ value: AVAsynchronousKeyValueLoading, keys: [String], by deadline: DispatchTime,
    cancel: () -> Void
  ) -> Bool {
    let done = DispatchSemaphore(value: 0)
    value.loadValuesAsynchronously(forKeys: keys) { done.signal() }
    if done.wait(timeout: deadline) == .timedOut {
      cancel()
      _ = done.wait(timeout: .now() + .seconds(2))
      return false
    }
    return keys.allSatisfy { value.statusOfValue(forKey: $0, error: nil) == .loaded }
  }

  /// What a player plays of `video`, all it needs of the file read by `deadline`; nil when
  /// it is not, or holds a codec the chat does not offer or pictures too large. Away from
  /// the main thread: the player read the file again there, and a slow one held the window
  /// up (audit 21-Dec, NA211). `check` is given when there are more pictures to look at than
  /// [checkTime] allows: the player goes on with it.
  static func playable(_ video: OpenedVideo, by deadline: DispatchTime, check: inout SizeCheck?)
    -> AVPlayerItem?
  {
    let asset = video.asset()
    guard loaded(asset, keys: ["tracks", "duration"], by: deadline, cancel: asset.cancelLoading),
      codecsAllowed(asset)
    else { return nil }
    let sizes = SizeCheck(asset, of: video)
    switch sizes.go(until: min(deadline, .now() + checkTime)) {
    case .allowed: break
    case .tooLarge: return nil
    case .more: check = sizes
    }
    let item = AVPlayerItem(asset: asset)
    // The output hands over pictures as they are stored; phones store upright videos as
    // sideways pictures and a rotation (the track's preferred transform). A composition
    // made from the asset's own properties turns them as the file says.
    if let track = asset.tracks(withMediaType: .video).first {
      guard
        loaded(
          track,
          keys: [
            "preferredTransform", "naturalSize", "nominalFrameRate", "minFrameDuration",
            "timeRange", "segments", "formatDescriptions",
          ], by: deadline, cancel: asset.cancelLoading)
      else { return nil }
      if !track.preferredTransform.isIdentity {
        item.videoComposition = AVMutableVideoComposition(propertiesOf: asset)
      }
    }
    return item
  }

  /// The picture a reading gives, set on the generator's thread before it signals.
  final class Picture: @unchecked Sendable {
    var image: CGImage?
  }

  /// The first picture as a JPEG at most `maxWidth` wide, the size and the length; nil
  /// when there is no picture to read, or none within [probeTime].
  static func probe(path: String, heads: [VideoHead], maxWidth: Int) -> [String: Any]? {
    let deadline = DispatchTime.now() + probeTime
    guard let opened = OpenedVideo(path: path, heads: heads) else { return nil }
    // Kept until the reading is done: the asset holds it only weakly.
    defer { withExtendedLifetime(opened) {} }
    let asset = opened.asset()
    // Read apart under the same deadline, so that what follows never waits on the file.
    guard
      loaded(asset, keys: ["tracks", "duration"], by: deadline, cancel: asset.cancelLoading),
      codecsAllowed(asset),
      // The first picture is among those looked at, however many there are.
      SizeCheck(asset, of: opened).go(until: min(deadline, .now() + checkTime)) != .tooLarge
    else { return nil }
    guard let track = asset.tracks(withMediaType: .video).first,
      loaded(
        track, keys: ["naturalSize", "preferredTransform"], by: deadline,
        cancel: asset.cancelLoading)
    else { return nil }
    let size = track.naturalSize.applying(track.preferredTransform)
    guard pictureSizeAllowed(width: Double(abs(size.width)), height: Double(abs(size.height)))
    else { return nil }
    let generator = AVAssetImageGenerator(asset: asset)
    generator.appliesPreferredTrackTransform = true
    generator.maximumSize = CGSize(width: maxWidth, height: maxWidth * 4)
    // Asked for apart, so that a reading that takes too long is cancelled for real rather
    // than left holding its thread.
    let picture = Picture()
    let done = DispatchSemaphore(value: 0)
    generator.generateCGImagesAsynchronously(forTimes: [NSValue(time: .zero)]) {
      _, image, _, outcome, _ in
      if outcome == .succeeded { picture.image = image }
      done.signal()
    }
    if done.wait(timeout: deadline) == .timedOut {
      generator.cancelAllCGImageGeneration()
      _ = done.wait(timeout: .now() + .seconds(2))
      return nil
    }
    guard let image = picture.image else { return nil }
    let rep = NSBitmapImageRep(cgImage: image)
    guard let jpeg = rep.representation(using: .jpeg, properties: [.compressionFactor: 0.75])
    else { return nil }
    let seconds = CMTimeGetSeconds(asset.duration)
    return [
      "thumb": FlutterStandardTypedData(bytes: jpeg),
      "width": Int(abs(size.width)),
      "height": Int(abs(size.height)),
      "durationMs": seconds.isFinite ? Int(seconds * 1000) : 0,
    ]
  }
}

/// A video playing: AVPlayer's pictures, taken as they are due, handed to Flutter.
final class VideoPlayer: NSObject, FlutterTexture {
  let player: AVPlayer
  var textureId: Int64 = 0
  private let output: AVPlayerItemVideoOutput
  private weak var textures: FlutterTextureRegistry?
  private var timer: Timer?
  private var latest: CVPixelBuffer?
  private let lock = NSLock()
  private var ended = false
  private var tooLarge = false
  private var observer: NSObjectProtocol?

  /// The file it plays, kept while it plays: its asset holds it only weakly.
  private let video: OpenedVideo

  init(video: OpenedVideo, item: AVPlayerItem, textures: FlutterTextureRegistry) {
    self.video = video
    output = AVPlayerItemVideoOutput(pixelBufferAttributes: [
      kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
      kCVPixelBufferMetalCompatibilityKey as String: true,
    ])
    item.add(output)
    player = AVPlayer(playerItem: item)
    self.textures = textures
    super.init()
    observer = NotificationCenter.default.addObserver(
      forName: .AVPlayerItemDidPlayToEndTime, object: item, queue: .main
    ) { [weak self] _ in self?.ended = true }
  }

  func start() {
    // In the common modes, so pictures keep coming while a menu is open or the window is
    // being resized.
    let timer = Timer(timeInterval: 1.0 / 60, repeats: true) { [weak self] _ in
      self?.takePicture()
    }
    RunLoop.main.add(timer, forMode: .common)
    self.timer = timer
  }

  private func takePicture() {
    let time = output.itemTime(forHostTime: CACurrentMediaTime())
    guard output.hasNewPixelBuffer(forItemTime: time),
      let buffer = output.copyPixelBuffer(forItemTime: time, itemTimeForDisplay: nil)
    else { return }
    guard
      pictureSizeAllowed(
        width: Double(CVPixelBufferGetWidth(buffer)),
        height: Double(CVPixelBufferGetHeight(buffer)))
    else {
      stopTooLarge()
      return
    }
    lock.lock()
    latest = buffer
    lock.unlock()
    textures?.textureFrameAvailable(textureId)
  }

  /// Too large to play: it stops here for good, and says why.
  private func stopTooLarge() {
    tooLarge = true
    ended = true
    player.pause()
    timer?.invalidate()
    timer = nil
  }

  /// Goes on with `check` while this plays, away from the main thread: at a picture too large
  /// the video is let go of, before playing comes to it.
  func goOn(_ check: SizeCheck) {
    DispatchQueue(label: "fogata.video.sizes", qos: .utility).async { [weak self] in
      while true {
        switch check.go(until: .now() + .milliseconds(200)) {
        case .allowed: return
        case .more: if self == nil { return }
        case .tooLarge:
          DispatchQueue.main.async {
            guard let self = self else { return }
            self.stopTooLarge()
            self.player.replaceCurrentItem(with: nil)
          }
          return
        }
      }
    }
  }

  func copyPixelBuffer() -> Unmanaged<CVPixelBuffer>? {
    lock.lock()
    defer { lock.unlock() }
    guard let buffer = latest else { return nil }
    return Unmanaged.passRetained(buffer)
  }

  func play() {
    if tooLarge { return }
    if ended {
      player.seek(to: .zero)
      ended = false
    }
    player.play()
  }

  func seek(ms: Int) {
    ended = false
    player.seek(
      to: CMTime(value: CMTimeValue(ms), timescale: 1000), toleranceBefore: .zero,
      toleranceAfter: .zero)
  }

  func state() -> [String: Any] {
    let item = player.currentItem
    let position = CMTimeGetSeconds(player.currentTime())
    let duration = item.map { CMTimeGetSeconds($0.duration) } ?? 0
    // The size of the last picture read, as on Linux and Windows: none until one was.
    lock.lock()
    let shown =
      latest.map { (CVPixelBufferGetWidth($0), CVPixelBufferGetHeight($0)) } ?? (0, 0)
    lock.unlock()
    var state: [String: Any] = [
      "positionMs": position.isFinite ? Int(position * 1000) : 0,
      "durationMs": duration.isFinite ? Int(duration * 1000) : 0,
      "playing": player.rate != 0,
      "ended": ended,
      "width": shown.0,
      "height": shown.1,
    ]
    if tooLarge {
      state["error"] = "its pictures are too large to play"
    } else if let error = item?.error {
      state["error"] = error.localizedDescription
    }
    return state
  }

  func stop() {
    timer?.invalidate()
    timer = nil
    player.pause()
    if let observer = observer {
      NotificationCenter.default.removeObserver(observer)
    }
    player.replaceCurrentItem(with: nil)
  }
}
