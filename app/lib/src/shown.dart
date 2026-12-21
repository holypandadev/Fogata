import 'package:flutter/foundation.dart';

/// Whether the window can be seen: false while it is hidden in the tray or minimized.
/// What only changes what is drawn (pulses, clocks, statistics read for the screen)
/// waits meanwhile.
final windowShown = ValueNotifier<bool>(true);

/// Whether news that comes now counts as unseen: while the window is hidden or minimized
/// ([windowShown]); and where nothing tells the application its window was minimized
/// (Linux on Wayland), while the window is without the focus. The window keeps it up to
/// date (`followAway`); the chat shown is read only while it is false.
final windowAway = ValueNotifier<bool>(false);
