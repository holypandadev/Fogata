cmake_minimum_required(VERSION 3.13)
project(runner LANGUAGES C CXX)

# Define the application target. To change its name, change BINARY_NAME in the
# top-level CMakeLists.txt, not the value here, or `flutter run` will no longer
# work.
#
# Any new source files that you add to the application should be added here.
# xdg-activation, through which a window asks for attention on Wayland (desktop_channel.cc):
# its client code is generated from wayland-protocols' description by wayland-scanner, both
# of which GTK's own development package brings.
pkg_check_modules(WAYLAND_CLIENT REQUIRED IMPORTED_TARGET wayland-client)
pkg_get_variable(WAYLAND_PROTOCOLS_DIR wayland-protocols pkgdatadir)
pkg_get_variable(WAYLAND_SCANNER_PATH wayland-scanner wayland_scanner)
if(NOT WAYLAND_PROTOCOLS_DIR OR NOT WAYLAND_SCANNER_PATH)
  message(FATAL_ERROR "wayland-protocols and wayland-scanner are needed (libwayland-dev, wayland-protocols)")
endif()
set(XDG_ACTIVATION_XML "${WAYLAND_PROTOCOLS_DIR}/staging/xdg-activation/xdg-activation-v1.xml")
set(XDG_ACTIVATION_DIR "${CMAKE_CURRENT_BINARY_DIR}/wayland")
add_custom_command(
  OUTPUT "${XDG_ACTIVATION_DIR}/xdg-activation-v1-client-protocol.h"
         "${XDG_ACTIVATION_DIR}/xdg-activation-v1-protocol.c"
  COMMAND ${CMAKE_COMMAND} -E make_directory "${XDG_ACTIVATION_DIR}"
  COMMAND "${WAYLAND_SCANNER_PATH}" client-header "${XDG_ACTIVATION_XML}"
          "${XDG_ACTIVATION_DIR}/xdg-activation-v1-client-protocol.h"
  COMMAND "${WAYLAND_SCANNER_PATH}" private-code "${XDG_ACTIVATION_XML}"
          "${XDG_ACTIVATION_DIR}/xdg-activation-v1-protocol.c"
  DEPENDS "${XDG_ACTIVATION_XML}"
  VERBATIM
)

add_executable(${BINARY_NAME}
  "main.cc"
  "my_application.cc"
  "desktop_channel.cc"
  "${XDG_ACTIVATION_DIR}/xdg-activation-v1-protocol.c"
  "${FLUTTER_MANAGED_DIR}/generated_plugin_registrant.cc"
)
target_include_directories(${BINARY_NAME} PRIVATE "${XDG_ACTIVATION_DIR}")

# Apply the standard set of build settings. This can be removed for applications
# that need different build settings.
apply_standard_settings(${BINARY_NAME})
# A position-independent executable, so address space randomisation moves its code too
# (the default of most toolchains, said here so that none leaves it out).
target_compile_options(${BINARY_NAME} PRIVATE -fPIE)
target_link_options(${BINARY_NAME} PRIVATE -pie)

# Add preprocessor definitions for the application ID.
add_definitions(-DAPPLICATION_ID="${APPLICATION_ID}")

# Add dependency libraries. Add any application-specific dependencies here.
target_link_libraries(${BINARY_NAME} PRIVATE flutter)
target_link_libraries(${BINARY_NAME} PRIVATE PkgConfig::GTK)
target_link_libraries(${BINARY_NAME} PRIVATE PkgConfig::WAYLAND_CLIENT)
# dlopen, to put back EGL's client API (my_application.cc).
target_link_libraries(${BINARY_NAME} PRIVATE ${CMAKE_DL_LIBS})

target_include_directories(${BINARY_NAME} PRIVATE "${CMAKE_SOURCE_DIR}")
