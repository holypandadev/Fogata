# Everything the WebRTC build is made from, pinned by commit. Sourced by the other scripts.

# Chromium's tools: gclient, gn, ninja and the toolchains they fetch. The depot_tools
# WebRTC's DEPS names on branch-head 8195 (2e69d295, which gclient also fetches into the
# tree for the hooks); the one pinned before was 96a7c141, for 8154.
DEPOT_TOOLS_URL=https://chromium.googlesource.com/chromium/tools/depot_tools.git
DEPOT_TOOLS_COMMIT=2e69d2953ddf4a4c671c701773991ff68475db00

# WebRTC branch-head 8195, the branch of Chrome 160: af168e84, the commit of every 160 on
# the Stable channel, 160.0.8195.19 (Mac and Windows on 2026-12-09) to 160.0.8195.45 (Mac,
# Windows, 2026-12-16) (chromiumdash, fetch_releases). Linux's Stable channel still ships
# 159 (8154) as of 2026-12-20.
# gclient fetches its dependencies (build, third_party, clang, sysroots) at the commits
# its DEPS file names.
WEBRTC_URL=https://webrtc.googlesource.com/src.git
WEBRTC_BRANCH=refs/branch-heads/8195
WEBRTC_COMMIT=af168e84bf68c2224eb4646cb142d0552276cf8e

# webrtc-sdk's C++ wrapper (libwebrtc.m150.7871.07), the API the Linux and Windows
# plugin is written against.
WRAPPER_URL=https://github.com/webrtc-sdk/libwebrtc.git
WRAPPER_COMMIT=4515f9ccdca75e2454e204f326f1d7129cad678e

# webrtc-sdk's WebRTC branch the patches in patches/ were taken from (m150_release), for
# reference: the scripts never fetch it.
SDK_URL=https://github.com/webrtc-sdk/webrtc.git
SDK_COMMIT=2a0b27762f1e05d7ac86c1c36fc2b51cca7fe229

# The name of what this builds, as libwebrtc_version.ini of the plugin names it. Raise the
# last number with every change of the patches or the arguments.
LIBWEBRTC_VERSION=fogata-libwebrtc.m160.8195.4
