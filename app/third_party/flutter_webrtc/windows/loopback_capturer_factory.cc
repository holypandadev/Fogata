#ifdef _WIN32

#include "application_loopback_capturer.h"

#include <tlhelp32.h>

#include <unordered_map>

namespace flutter_webrtc_plugin {

namespace {

// When process `pid` started; 0 if it cannot be told.
ULONGLONG StartOf(DWORD pid) {
  HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
  if (process == nullptr) return 0;
  FILETIME start = {}, end = {}, kernel = {}, user = {};
  const BOOL ok = GetProcessTimes(process, &start, &end, &kernel, &user);
  CloseHandle(process);
  if (!ok) return 0;
  return (static_cast<ULONGLONG>(start.dwHighDateTime) << 32) | start.dwLowDateTime;
}

// Fogata: whether this process is `pid` or was started by it, directly or through others
// (File Explorer starts what is opened from it): the sound of `pid` and its children is then
// this application's too, its calls among it, and the others would hear themselves back
// (audit 21-Dec, NA203). A process's number is given again once it ends: one that started
// after its "child" is not its parent. Unable to look: taken to be.
bool RunsThisProcess(DWORD pid) {
  HANDLE all = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
  if (all == INVALID_HANDLE_VALUE) return true;
  std::unordered_map<DWORD, DWORD> parents;
  PROCESSENTRY32W entry = {};
  entry.dwSize = sizeof(entry);
  for (BOOL more = Process32FirstW(all, &entry); more;
       more = Process32NextW(all, &entry)) {
    parents[entry.th32ProcessID] = entry.th32ParentProcessID;
  }
  CloseHandle(all);
  DWORD at = GetCurrentProcessId();
  // No line of parents is longer than there are processes.
  for (size_t i = 0; i <= parents.size(); i++) {
    if (at == pid) return true;
    const auto parent = parents.find(at);
    if (parent == parents.end() || parent->second == 0) return false;
    const ULONGLONG child_start = StartOf(at);
    const ULONGLONG parent_start = StartOf(parent->second);
    if (child_start != 0 && parent_start != 0 && parent_start > child_start) {
      return false;
    }
    at = parent->second;
  }
  return false;
}

}  // namespace

// ---------------------------------------------------------------------------
// CreateLoopbackCapturer — Windows factory implementation
// Creates an ApplicationLoopbackCapturer. For a window (its id is its HWND as a
// decimal string) it captures only that window's process and its children.
// Fogata: a window whose process cannot be found (the window closed meanwhile,
// an id that is no window), or one of the program that started this application,
// gets no capturer at all, never all-system audio; a
// screen gets every application's sound but this one's.
// ---------------------------------------------------------------------------
std::unique_ptr<LoopbackCapturer> CreateLoopbackCapturer(
    const std::string& source_id,
    bool window) {
  if (!window) {
    return std::unique_ptr<LoopbackCapturer>(new ApplicationLoopbackCapturer());
  }
  DWORD pid = 0;
  try {
    HWND hwnd = reinterpret_cast<HWND>(
        static_cast<uintptr_t>(std::stoull(source_id)));
    if (hwnd && IsWindow(hwnd)) {
      GetWindowThreadProcessId(hwnd, &pid);
    }
  } catch (...) {
    pid = 0;
  }
  if (pid == 0 || RunsThisProcess(pid)) {
    return nullptr;
  }
  auto* cap = new ApplicationLoopbackCapturer();
  cap->SetTargetProcessId(pid);
  return std::unique_ptr<LoopbackCapturer>(cap);
}

}  // namespace flutter_webrtc_plugin

#endif  // _WIN32
