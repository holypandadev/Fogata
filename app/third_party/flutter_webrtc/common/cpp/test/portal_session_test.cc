// A shared screen's start through the desktop portal (linux/portal_screen_capturer.cc), the
// plugin's own code against a portal played by the test on a session bus of its own (GLib's
// test bus; the person's session is not reached): a start is always answered, once, also
// when the portal closes the session before the share began or never answers a request
// (audit 21-Dec, NA206), and what a slow portal offers is asked for again (NA219). A call the
// portal is slow to reply to is waited for as long as the plugin says, not D-Bus's own time
// (item 54).

#include <gio/gio.h>

#include <cstdio>
#include <string>
#include <vector>

#include "portal_screen_capturer.h"

using flutter_webrtc_plugin::PortalScreenCapturer;

namespace {

int failures = 0;

void Check(bool ok, const std::string& what) {
  if (!ok) {
    std::printf("FAIL: %s\n", what.c_str());
    failures++;
  }
}

constexpr char kPath[] = "/org/freedesktop/portal/desktop";
constexpr char kXml[] =
    "<node><interface name='org.freedesktop.portal.ScreenCast'>"
    "<method name='CreateSession'><arg type='a{sv}' direction='in'/>"
    "<arg type='o' direction='out'/></method>"
    "<method name='SelectSources'><arg type='o' direction='in'/>"
    "<arg type='a{sv}' direction='in'/><arg type='o' direction='out'/></method>"
    "<method name='Start'><arg type='o' direction='in'/><arg type='s' direction='in'/>"
    "<arg type='a{sv}' direction='in'/><arg type='o' direction='out'/></method>"
    "<method name='OpenPipeWireRemote'><arg type='o' direction='in'/>"
    "<arg type='a{sv}' direction='in'/><arg type='h' direction='out'/></method>"
    "<property name='AvailableSourceTypes' type='u' access='read'/>"
    "<property name='AvailableCursorModes' type='u' access='read'/>"
    "</interface></node>";

// What the portal does in this case.
struct Portal {
  bool answers_create = true;
  bool answers_select = true;
  // Closes the session as the sources are asked for.
  bool closes = false;
  // The person picks a screen in the dialog (else dismisses it).
  bool shares = false;
  // OpenPipeWireRemote is replied to, with an error, this long after it is asked.
  guint remote_after_ms = 0;
  // How many property reads fail before they are told.
  int untold = 0;
  std::vector<std::string> asked;
  uint32_t types = 0;
  uint32_t cursor = 0;
};
Portal portal;

std::string Path(const char* kind, const char* sender, GVariant* options, const char* key) {
  const char* token = "";
  g_variant_lookup(options, key, "&s", &token);
  std::string name = sender + 1;
  for (auto& c : name) {
    if (c == '.') c = '_';
  }
  return std::string(kPath) + "/" + kind + "/" + name + "/" + token;
}

void Respond(GDBusConnection* bus, const char* sender, const std::string& request,
             uint32_t code, GVariant* results) {
  g_dbus_connection_emit_signal(bus, sender, request.c_str(), "org.freedesktop.portal.Request",
                                "Response", g_variant_new("(u@a{sv})", code, results), nullptr);
}

GVariant* Nothing() {
  return g_variant_new_array(G_VARIANT_TYPE("{sv}"), nullptr, 0);
}

void OnCall(GDBusConnection* bus, const gchar* sender, const gchar*, const gchar*,
            const gchar* method, GVariant* parameters, GDBusMethodInvocation* call, gpointer) {
  const std::string name = method;
  portal.asked.push_back(name);
  GVariant* options =
      g_variant_get_child_value(parameters, g_variant_n_children(parameters) - 1);
  if (name == "OpenPipeWireRemote") {
    g_variant_unref(options);
    g_timeout_add(
        portal.remote_after_ms,
        [](gpointer data) -> gboolean {
          g_dbus_method_invocation_return_dbus_error(static_cast<GDBusMethodInvocation*>(data),
                                                     "org.freedesktop.DBus.Error.Failed",
                                                     "said late");
          return G_SOURCE_REMOVE;
        },
        call);
    return;
  }
  const std::string request = Path("request", sender, options, "handle_token");
  const std::string from = sender;
  g_dbus_method_invocation_return_value(call, g_variant_new("(o)", request.c_str()));
  if (name == "CreateSession" && portal.answers_create) {
    const std::string session = Path("session", from.c_str(), options, "session_handle_token");
    GVariantBuilder b;
    g_variant_builder_init(&b, G_VARIANT_TYPE_VARDICT);
    g_variant_builder_add(&b, "{sv}", "session_handle", g_variant_new_string(session.c_str()));
    Respond(bus, from.c_str(), request, 0, g_variant_builder_end(&b));
  } else if (name == "SelectSources") {
    g_variant_lookup(options, "types", "u", &portal.types);
    g_variant_lookup(options, "cursor_mode", "u", &portal.cursor);
    if (portal.closes) {
      const char* session = nullptr;
      g_variant_get_child(parameters, 0, "&o", &session);
      g_dbus_connection_emit_signal(bus, from.c_str(), session, "org.freedesktop.portal.Session",
                                    "Closed", nullptr, nullptr);
    } else if (portal.answers_select) {
      Respond(bus, from.c_str(), request, 0, Nothing());
    }
  } else if (name == "Start") {
    if (portal.shares) {
      Respond(bus, from.c_str(), request, 0,
              g_variant_new_parsed("{'streams': <[(uint32 7, {'source_type': <uint32 1>})]>}"));
    } else {
      // The person dismisses the dialog.
      Respond(bus, from.c_str(), request, 1, Nothing());
    }
  }
  g_variant_unref(options);
}

GVariant* OnProperty(GDBusConnection*, const gchar*, const gchar*, const gchar*,
                     const gchar* name, GError** error, gpointer) {
  if (portal.untold > 0) {
    portal.untold--;
    g_set_error(error, G_DBUS_ERROR, G_DBUS_ERROR_NO_REPLY, "starting");
    return nullptr;
  }
  return g_variant_new_uint32(std::string(name) == "AvailableSourceTypes" ? 3 : 7);
}

struct Told {
  int answers = 0;
  bool started = false;
  int ended = 0;
  std::string error;
};

// Starts a share and runs the main loop until it is answered, [most_ms] at most, and a
// moment more for an answer given twice.
Told Share(int most_ms) {
  Told told;
  PortalScreenCapturer capturer;
  capturer.Start(
      true, 30, [](int, int, const uint8_t*, int, const uint8_t*, int, const uint8_t*, int) {},
      [&told](bool started, const std::string& error) {
        told.answers++;
        told.started = started;
        told.error = error;
      },
      [&told] { told.ended++; });
  const gint64 until = g_get_monotonic_time() + gint64(most_ms) * 1000;
  while (told.answers == 0 && g_get_monotonic_time() < until) {
    g_main_context_iteration(nullptr, FALSE);
    g_usleep(500);
  }
  const gint64 more = g_get_monotonic_time() + 200 * 1000;
  while (g_get_monotonic_time() < more) {
    g_main_context_iteration(nullptr, FALSE);
    g_usleep(500);
  }
  return told;
}

void Answered(const Told& told, const std::string& what, const std::string& error) {
  Check(told.answers == 1, what + ": answered " + std::to_string(told.answers) + " times");
  Check(!told.started, what + ": told it started");
  Check(told.error.find(error) != std::string::npos, what + ": told \"" + told.error + "\"");
  Check(told.ended == 0, what + ": a share that never began ended");
}

}  // namespace

int main() {
  GTestDBus* own = g_test_dbus_new(G_TEST_DBUS_NONE);
  g_test_dbus_up(own);
  GError* error = nullptr;
  GDBusConnection* bus = g_dbus_connection_new_for_address_sync(
      g_test_dbus_get_bus_address(own),
      static_cast<GDBusConnectionFlags>(G_DBUS_CONNECTION_FLAGS_AUTHENTICATION_CLIENT |
                                        G_DBUS_CONNECTION_FLAGS_MESSAGE_BUS_CONNECTION),
      nullptr, nullptr, &error);
  if (bus == nullptr) {
    std::printf("FAIL: no bus of its own: %s\n", error->message);
    return 1;
  }
  g_dbus_connection_set_exit_on_close(bus, FALSE);
  GDBusNodeInfo* info = g_dbus_node_info_new_for_xml(kXml, nullptr);
  static const GDBusInterfaceVTable vtable = {OnCall, OnProperty, nullptr, {nullptr}};
  g_dbus_connection_register_object(bus, kPath, info->interfaces[0], &vtable, nullptr, nullptr,
                                    nullptr);
  bool named = false;
  g_bus_own_name_on_connection(
      bus, "org.freedesktop.portal.Desktop", G_BUS_NAME_OWNER_FLAGS_NONE,
      [](GDBusConnection*, const gchar*, gpointer data) { *static_cast<bool*>(data) = true; },
      nullptr, &named, nullptr);
  while (!named) g_main_context_iteration(nullptr, TRUE);

  Answered(Share(5000), "the dialog dismissed", "cancelled");
  Check(portal.types == 3 && portal.cursor == 2, "screens and windows, with the pointer");

  portal = Portal();
  portal.closes = true;
  Answered(Share(5000), "the session closed before the share began", "closed the session");

  portal = Portal();
  portal.answers_create = false;
  Answered(Share(5000), "no answer to CreateSession", "CreateSession: the portal did not answer");

  portal = Portal();
  portal.answers_select = false;
  Answered(Share(5000), "no answer to SelectSources", "SelectSources: the portal did not answer");

  portal = Portal();
  portal.untold = 2;
  Answered(Share(5000), "a portal that was starting", "cancelled");
  Check(portal.types == 3 && portal.cursor == 2, "what a slow portal offers is asked for again");

  // The test's plugin waits 1.5 s for a reply: one after 1 s is heard, one after 3 s is not
  // (that call's own reply then goes nowhere).
  portal = Portal();
  portal.shares = true;
  portal.remote_after_ms = 1000;
  Answered(Share(5000), "PipeWire's connection given late", "said late");
  portal.remote_after_ms = 3000;
  const gint64 asked = g_get_monotonic_time();
  Answered(Share(5000), "PipeWire's connection never given", "OpenPipeWireRemote: ");
  Check(g_get_monotonic_time() - asked < 2800 * 1000, "the time given to a reply is the plugin's");

  if (failures == 0) std::printf("portal_session_test: ok\n");
  // The bus goes with the process: GTestDBus waits for the connection the plugin keeps.
  g_test_dbus_stop(own);
  return failures == 0 ? 0 : 1;
}
