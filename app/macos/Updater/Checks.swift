// What Fogata Updater requires of a new version before it puts it in place of the installed
// one (main.swift), apart from the arguments: kept in a file of its own so that
// tools/beta/test-macos-updater.sh can try it on bundles signed for the test.

import Foundation
import Security

enum Checks {
  /// Fogata's identifier, and the App Sandbox: debug and profile builds, signed by the same
  /// team but run outside the sandbox (app/macos/Runner/DebugProfile.entitlements), are not
  /// versions to install.
  static let fogataRequirement =
    "identifier \"dev.holypanda.fogata\" and entitlement[\"com.apple.security.app-sandbox\"] exists"

  /// The most builds a new version may be above the installed one: a release of the rescue
  /// key may go that far (MAX_RESCUE_STEP in crates/fogata-update/src/lib.rs), any other less.
  static let maxBuildStep: UInt64 = 2000

  /// The requirement a new version's signature must meet: Apple's chain, the team, Fogata.
  static func requirement(team: String) -> String {
    "anchor apple generic and certificate leaf[subject.OU] = \"\(team)\" and \(fogataRequirement)"
  }

  /// A build number as Fogata's builds carry it in CFBundleVersion: digits only.
  static func build(_ value: Any?) -> UInt64? {
    guard let text = value as? String, !text.isEmpty, text.count <= 18,
      text.allSatisfy({ $0.isASCII && $0.isNumber })
    else { return nil }
    return UInt64(text)
  }

  /// The Info.plist and the entitlements the code at `code` was signed with.
  static func signed(_ code: SecStaticCode) -> (plist: [String: Any], entitlements: [String: Any])? {
    var info: CFDictionary?
    let flags = SecCSFlags(rawValue: kSecCSSigningInformation | kSecCSRequirementInformation)
    guard SecCodeCopySigningInformation(code, flags, &info) == errSecSuccess,
      let dictionary = info as? [String: Any],
      let plist = dictionary[kSecCodeInfoPList as String] as? [String: Any]
    else { return nil }
    let entitlements = dictionary[kSecCodeInfoEntitlementsDict as String] as? [String: Any] ?? [:]
    return (plist, entitlements)
  }

  /// The build of the installed bundle, as its signed Info.plist says.
  static func installedBuild(_ installed: URL) -> UInt64? {
    var code: SecStaticCode?
    guard SecStaticCodeCreateWithPath(installed as CFURL, [], &code) == errSecSuccess, let code,
      let (plist, _) = signed(code)
    else { return nil }
    return build(plist["CFBundleVersion"])
  }

  /// Why the bundle at `copy` may not replace the installed one, or nil if it may: its
  /// signature must be valid and meet `requirement`, it must run in the App Sandbox, and its
  /// build, as the Info.plist its signature seals says, must be above the installed build
  /// (never the same or older: the build rules Fogata applies before it downloads a release
  /// hold here too, whoever put the bundle where the helper takes it) and at most
  /// `maxBuildStep` above it.
  static func refusal(newVersion copy: URL, installedBuild: UInt64, requirement text: String)
    -> String?
  {
    var requirement: SecRequirement?
    guard SecRequirementCreateWithString(text as CFString, [], &requirement) == errSecSuccess,
      let requirement
    else { return "cannot make the signing requirement" }
    var code: SecStaticCode?
    guard SecStaticCodeCreateWithPath(copy as CFURL, [], &code) == errSecSuccess, let code else {
      return "the new version is not code"
    }
    let flags = SecCSFlags(
      rawValue: kSecCSCheckAllArchitectures | kSecCSCheckNestedCode | kSecCSStrictValidate)
    let checked = SecStaticCodeCheckValidity(code, flags, requirement)
    guard checked == errSecSuccess else {
      return "the new version is not a sandboxed Fogata signed as required (\(checked))"
    }
    guard let (plist, entitlements) = signed(code) else {
      return "cannot read what the new version's signature seals"
    }
    guard entitlements["com.apple.security.app-sandbox"] as? Bool == true else {
      return "the new version does not run in the App Sandbox"
    }
    guard let newBuild = build(plist["CFBundleVersion"]) else {
      return "the new version carries no build number"
    }
    guard newBuild > installedBuild else {
      return "the new version is build \(newBuild), not newer than the installed build \(installedBuild)"
    }
    guard newBuild - installedBuild <= maxBuildStep else {
      return "the new version is build \(newBuild), more than \(maxBuildStep) above the installed build \(installedBuild)"
    }
    return nil
  }
}

/// What macOS answered to opening an application, told on a thread of its own, maybe long
/// after `open` (main.swift) stopped waiting for it.
final class Launch: @unchecked Sendable {
  enum State { case asked, opened, failed }

  private let lock = NSLock()
  private var told = State.asked

  var state: State {
    lock.lock()
    defer { lock.unlock() }
    return told
  }

  func answer(_ state: State) {
    lock.lock()
    defer { lock.unlock() }
    told = state
  }
}

/// Whether a new version just put in place and opened came up.
enum Watch {
  enum Outcome { case up, down, unknown }

  /// Looks every `pause` seconds, for `most` seconds at most: up once `mark` says so (the
  /// mark it leaves as its core starts), down when no copy runs any more without it
  /// (`running` asked twice, for one that starts itself again), unknown for one that still
  /// runs then, which is left running. One not seen to run yet, whose `launch` macOS has not
  /// answered, is still being opened (a first launch can take macOS longer than `open` waits,
  /// as it checks the whole bundle), not one that ended: it has `appear` seconds to show up
  /// (audit 22-Dec).
  static func newVersion(
    mark: () -> Bool, running: () -> Bool, launch: () -> Launch.State, most: TimeInterval,
    appear: TimeInterval = 300, pause: TimeInterval = 1
  ) -> Outcome {
    let start = Date()
    let end = start.addingTimeInterval(most)
    var seen = false
    while Date() < end {
      if mark() { return .up }
      if running() {
        seen = true
      } else if seen || launch() != .asked || Date().timeIntervalSince(start) >= appear {
        Thread.sleep(forTimeInterval: pause)
        if mark() { return .up }
        if !running() { return .down }
      }
      Thread.sleep(forTimeInterval: pause)
    }
    return mark() ? .up : .unknown
  }
}
