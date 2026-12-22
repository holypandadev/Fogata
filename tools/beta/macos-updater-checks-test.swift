// Tries Checks.refusal (app/macos/Updater/Checks.swift) on bundles that
// tools/beta/test-macos-updater.sh signed for the test (ad hoc, so Apple's chain and the team
// are left out of the requirement): arguments <folder of bundles> <installed build>. Each
// bundle is named <what it is>-<yes|no>.app, yes when the helper may install it.

import Foundation

let arguments = CommandLine.arguments
guard arguments.count == 3, let installed = UInt64(arguments[2]) else {
  FileHandle.standardError.write(Data("usage: <folder> <installed build>\n".utf8))
  exit(2)
}
let folder = URL(fileURLWithPath: arguments[1])
var failed = 0
let names = try FileManager.default.contentsOfDirectory(atPath: folder.path).sorted()
for name in names where name.hasSuffix("-yes.app") || name.hasSuffix("-no.app") {
  let expected = name.hasSuffix("-yes.app")
  let why = Checks.refusal(
    newVersion: folder.appendingPathComponent(name), installedBuild: installed,
    requirement: Checks.fogataRequirement)
  if (why == nil) != expected {
    print("FAIL: \(name): \(why ?? "taken")")
    failed += 1
  } else {
    print("ok: \(name): \(why ?? "taken")")
  }
}
// The release's requirement parses, and a bundle signed ad hoc does not meet it.
let underTeam = Checks.refusal(
  newVersion: folder.appendingPathComponent("newer-yes.app"), installedBuild: installed,
  requirement: Checks.requirement(team: "ABCDE12345"))
if underTeam == nil || underTeam == "cannot make the signing requirement" {
  print("FAIL: the release's requirement: \(underTeam ?? "taken")")
  failed += 1
}
if Checks.installedBuild(folder.appendingPathComponent("installed.app")) != installed {
  print("FAIL: the installed bundle's build is not read as \(installed)")
  failed += 1
}
// One macOS cannot open at all is down at once, not once its time to show up is over.
if Watch.newVersion(
  mark: { false }, running: { false }, launch: { .failed }, most: 0.5, appear: 60, pause: 0.01)
  != .down
{
  print("FAIL: a new version that cannot be opened is waited for")
  failed += 1
}
for (text, build) in [("7", UInt64(7)), ("0012", 12), ("", nil), ("1.2", nil), ("-3", nil),
  ("٣", nil), ("99999999999999999999", nil)] as [(String, UInt64?)]
{
  if Checks.build(text) != build {
    print("FAIL: build \"\(text)\" read as \(String(describing: Checks.build(text)))")
    failed += 1
  }
}
if Checks.build(7) != nil {
  print("FAIL: a number that is not a string read as a build")
  failed += 1
}
// A new version that says it is up, one that ends before that, one that starts itself again,
// and one that runs on without a word; and one macOS takes long to open, which is not one that
// ended (audit 22-Dec). `opened` is the look at which macOS says it opened it (nil, never).
typealias Case = (
  name: String, up: Int?, opened: Int?, runs: (Int) -> Bool, appear: TimeInterval,
  is: Watch.Outcome
)
let watched: [Case] = [
  ("comes up", 3, 0, { _ in true }, 60, .up),
  ("came up and was quit", 2, 0, { $0 < 2 }, 60, .up),
  ("ends before it is up", nil, 0, { $0 < 3 }, 60, .down),
  ("was opened and never ran", nil, 0, { _ in false }, 60, .down),
  ("starts itself again", 6, 0, { $0 != 2 }, 60, .up),
  ("runs on without a word", nil, 0, { _ in true }, 60, .unknown),
  ("is slow to open", 12, 8, { $0 >= 8 }, 60, .up),
  ("is slow to open and runs before macOS says so", 12, nil, { $0 >= 8 }, 60, .up),
  ("is slow to open and ends before it is up", nil, nil, { (8..<11).contains($0) }, 60, .down),
  ("is slow to open and ends unseen", nil, 8, { _ in false }, 60, .down),
  ("never opens", nil, nil, { _ in false }, 0.1, .down),
]
for one in watched {
  var looks = 0
  let outcome = Watch.newVersion(
    mark: { one.up.map { looks >= $0 } ?? false },
    running: {
      looks += 1
      return one.runs(looks)
    }, launch: { one.opened.map { looks >= $0 } ?? false ? .opened : .asked },
    // Only the one with no end waits the whole time: a loaded computer took over half a second
    // for a dozen looks.
    most: one.is == .unknown ? 0.5 : 60, appear: one.appear, pause: 0.01)
  if outcome != one.is {
    print("FAIL: a new version that \(one.name): \(outcome)")
    failed += 1
  }
}
exit(failed == 0 ? 0 : 1)
