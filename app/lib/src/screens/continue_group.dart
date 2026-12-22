import 'package:flutter/material.dart';

import '../app_state.dart';
import '../l10n.dart';
import '../names.dart';
import '../rust/api/types.dart';
import '../theme.dart';
import '../widgets.dart';

/// Longest name a group takes.
const _maxName = 60;

/// Asks who is left out of the new group that goes on from [group], and its name, and
/// makes it: for a group whose only manager lost their device.
Future<void> showContinueGroup(BuildContext context, UiGroup group) =>
    showFgDialog(
      context,
      maxWidth: 520,
      builder: (_) => AppScope(
        state: AppScope.read(context),
        child: _ContinueGroup(group: group),
      ),
    );

/// The name proposed for the group that goes on from one called [name]: told apart from it,
/// and no longer than a name may be.
@visibleForTesting
String continuedName(String name) {
  // Counted in code points, as the core and the field count it: a family emoji is one
  // character and seven of them (audit 22-Dec, D8). Cut between whole characters.
  var room = _maxName - l10n.groupSettingsContinueName('').runes.length;
  final kept = name.characters
      .takeWhile((c) => (room -= c.runes.length) >= 0)
      .toString()
      .trim();
  return l10n.groupSettingsContinueName(kept);
}

class _ContinueGroup extends StatefulWidget {
  const _ContinueGroup({required this.group});
  final UiGroup group;

  @override
  State<_ContinueGroup> createState() => _ContinueGroupState();
}

class _ContinueGroupState extends State<_ContinueGroup> {
  late final _name = TextEditingController(
    text: continuedName(widget.group.name),
  );
  final Set<String> _without = {};
  bool _busy = false;

  @override
  void initState() {
    super.initState();
    _name.addListener(() => setState(() {}));
  }

  @override
  void dispose() {
    _name.dispose();
    super.dispose();
  }

  Future<void> _make() async {
    // Pressed again before the button shows it is under way: one group is made
    // (audit 22-Dec, D4).
    if (_busy) return;
    final state = AppScope.read(context);
    final name = tidyName(_name.text);
    setState(() => _busy = true);
    final made = await state.continueGroup(
      widget.group.id,
      name,
      _without.toList(),
    );
    if (!mounted) return;
    setState(() => _busy = false);
    if (!made) return;
    Navigator.of(context).pop();
    state.closeGroupSettings();
    state.say(l10n.groupSettingsContinueMade(name));
    state.goHome();
  }

  @override
  Widget build(BuildContext context) => PopScope(
    // While the group is made the dialog stays: closed, it would look called off, and the
    // group would be made and offered to everyone all the same (audit 22-Dec, D4).
    canPop: !_busy,
    child: _content(context),
  );

  Widget _content(BuildContext context) {
    final state = AppScope.of(context);
    final c = context.fg;
    final others = [
      for (final m
          in state.contacts.members[widget.group.id] ?? const <UiMember>[])
        if (!m.me) m,
    ]..sort((a, b) => a.rank.compareTo(b.rank));
    final ready = tidyName(_name.text).isNotEmpty && _without.isNotEmpty;
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Flexible(
          child: SingleChildScrollView(
            padding: const EdgeInsets.all(24),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Text(
                  l10n.groupSettingsContinueTitle,
                  style: hx(c.fg, size: 20, height: 1.3),
                ),
                const SizedBox(height: 6),
                Text(l10n.groupSettingsContinueText, style: tx(c.fg2)),
                const SizedBox(height: 20),
                Text(
                  l10n.newGroupName,
                  style: tx(c.fg2, size: 13, weight: w500),
                ),
                const SizedBox(height: 8),
                FgField(
                  controller: _name,
                  maxLength: _maxName,
                  label: l10n.newGroupName,
                ),
                NameNote(_name.text),
                const SizedBox(height: 20),
                Text(
                  l10n.groupSettingsContinueWho,
                  style: tx(c.fg2, size: 13, weight: w500),
                ),
                const SizedBox(height: 8),
                for (final m in others)
                  Semantics(
                    checked: _without.contains(m.person.id),
                    child: Pressable(
                      key: ValueKey('without-${m.person.id}'),
                      onTap: () => setState(() {
                        if (!_without.remove(m.person.id)) {
                          _without.add(m.person.id);
                        }
                      }),
                      label: m.person.name,
                      builder: (context, hovered) => Container(
                        height: 44,
                        color: hovered ? c.hover : null,
                        padding: const EdgeInsets.symmetric(horizontal: 12),
                        child: Row(
                          children: [
                            FgCheck(_without.contains(m.person.id)),
                            const SizedBox(width: 10),
                            Avatar(avatar: m.person.avatar, size: 24),
                            const SizedBox(width: 10),
                            Expanded(
                              child: Text(
                                m.person.name,
                                overflow: TextOverflow.ellipsis,
                                style: tx(c.fg),
                              ),
                            ),
                          ],
                        ),
                      ),
                    ),
                  ),
              ],
            ),
          ),
        ),
        Footer(
          children: [
            const Spacer(),
            FgButton(
              text: l10n.commonCancel,
              onTap: _busy ? null : () => Navigator.of(context).pop(),
            ),
            const SizedBox(width: 10),
            FgButton(
              key: const ValueKey('continue-make'),
              text: l10n.groupSettingsContinueMake,
              kind: Kind.primary,
              busy: _busy,
              onTap: ready && !_busy ? _make : null,
            ),
          ],
        ),
      ],
    );
  }
}
