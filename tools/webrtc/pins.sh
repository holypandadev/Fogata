# Everything the WebRTC build is made from, pinned by commit. Sourced by the other scripts.

# Chromium's tools: gclient, gn, ninja and the toolchains they fetch. The depot_tools
# WebRTC's DEPS names on branch-head 8154 (96a7c141, which gclient also fetches into the
# tree for the hooks); the one pinned before (8defb316, for 8127) is 35 commits older.
DEPOT_TOOLS_URL=https://chromium.googlesource.com/chromium/tools/depot_tools.git
DEPOT_TOOLS_COMMIT=96a7c1418eedaa6bea333a8941e8a0078681b4d0

# WebRTC branch-head 8154, the branch of Chrome 159: its only merge (8154@{#1}), the commit
# of every 159 on the Stable channel since 159.0.8154.58 (Mac and Windows on 2026-12-02,
# Linux on 2026-12-08), up to 159.0.8154.113 (Mac, Windows) and .112 (Linux) on 2026-12-17
# (chromiumdash, fetch_releases). The first ones (.13 to .34, from 2026-11-18) shipped the
# branch point a9a462f4, before that merge.
# gclient fetches its dependencies (build, third_party, clang, sysroots) at the commits
# its DEPS file names.
WEBRTC_URL=https://webrtc.googlesource.com/src.git
WEBRTC_BRANCH=refs/branch-heads/8154
WEBRTC_COMMIT=e4a7ca72d35873b589b3b5cb85bb016c60b2534d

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
LIBWEBRTC_VERSION=fogata-libwebrtc.m159.8154.1
