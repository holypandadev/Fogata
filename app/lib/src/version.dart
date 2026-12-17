/// This version of Fogata, as the window shows it: THIS_VERSION in
/// crates/fogata-update/src/lib.rs, pre-release part and all, so that a beta says which beta
/// it is (checked by test/version_test.dart and by fogata-update's own tests). The version in
/// pubspec.yaml is the same without the pre-release part, as Windows and macOS cannot carry
/// one in theirs.
const appVersion = '0.1.0-beta.14';

/// Whether [version] is a pre-release: a part after a `-` (`0.1.0-beta.14`), as semantic
/// versions write one, before any `+` of build details. `0.1.0` is a release.
bool isPreRelease(String version) => version.split('+').first.contains('-');
