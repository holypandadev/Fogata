import 'dart:async';

import 'package:flutter/material.dart';

import 'format.dart' show explain;
import 'icons.dart';
import 'l10n.dart';
import 'rust/api/update.dart' as api;
import 'state/piece.dart';
import 'theme.dart';
import 'widgets.dart';
import 'window.dart' show quitApplication;

/// Where updates of Fogata stand, as the core says (architecture.md, 5f): asked again
/// whenever it says they changed.
class Updates extends Piece {
  Updates({this.onArrived});

  /// Called once for each newer version that becomes ready to install.
  final void Function(api.UiUpdate status)? onArrived;

  /// Null until the core runs and says.
  api.UiUpdate? status;

  /// The build last announced through [onArrived].
  int? _announced;

  /// An install was asked for and has not ended.
  bool installing = false;

  /// Reads where updates stand now.
  Future<void> refresh() async {
    try {
      take(await api.updateStatus());
    } catch (_) {}
  }

  /// Takes what the core says now.
  @visibleForTesting
  void take(api.UiUpdate? now) {
    if (now == status) return;
    status = now;
    changed();
    final build = now?.releaseBuild?.toInt();
    if (now != null && ready && build != null && build != _announced) {
      _announced = build;
      onArrived?.call(now);
    }
  }

  /// A newer version is here, checked, and can be installed.
  bool get ready => status?.state == api.UiUpdateState.ready;

  /// The newer version was put in place and this one started again all the same: the start
  /// does not install it by itself once more, or it could go round for ever, but whoever
  /// wants to can (audit 21-Dec, CO205).
  bool get tookNot =>
      failed && status?.failureKind == api.UiUpdateFailure.didNotTake;

  /// The restart button is there: the version is ready, or one that did not take can be
  /// tried again.
  bool get canInstall => ready || tookNot;

  /// A newer version is being installed: restart was pressed ([installing]), or the core
  /// says so. It was ready, and its restart pill stays, busy.
  bool get underWay =>
      installing || status?.state == api.UiUpdateState.installing;

  /// This version must update to keep working with the newest, and that one is not ready
  /// yet: on its way, or getting it failed ([failed]). Not one being installed
  /// ([underWay]), which was ready and is not "on its way" again.
  bool get requiredNotReady =>
      (status?.required_ ?? false) && !canInstall && !underWay;

  /// Getting or installing the newer version failed; the core tries again by itself.
  bool get failed => status?.state == api.UiUpdateState.failed;

  /// [retry] was asked for and has not been answered.
  bool retrying = false;

  /// Asks friends, members and the releases page for the newer version again now, after
  /// a failure, rather than when the core would by itself.
  Future<void> retry() async {
    if (retrying) return;
    retrying = true;
    changed();
    try {
      await api.checkForUpdate();
    } catch (_) {}
    await refresh();
    retrying = false;
    changed();
  }

  /// How long an install that went through waits for the application to quit before it is
  /// no longer taken to be under way, as the core waits (`QUIT_WAIT` in
  /// crates/fogata-core/src/updates/mod.rs): a quit that was stopped leaves the button
  /// usable again.
  @visibleForTesting
  static Duration quitWait = const Duration(minutes: 5);

  Timer? _quitting;

  /// Installs the version that is ready and, with [quit], quits for the new one to start
  /// (the caller does otherwise: it must, at once). Null when it is under way; otherwise
  /// why it failed.
  Future<String?> install({bool quit = true}) async {
    installing = true;
    changed();
    try {
      await api.installUpdate();
    } catch (e) {
      installing = false;
      changed();
      return explain(e);
    }
    // With either caller: a quit the splash asks for can be stopped too (audit 21-Dec, BA203).
    _quitting?.cancel();
    _quitting = Timer(quitWait, () {
      installing = false;
      changed();
      // The core gave up waiting too and says so only when asked: its "installing" left
      // as it was would keep the pill busy (audit 21-Dec, UI102).
      unawaited(refresh());
    });
    if (quit) unawaited(quitApplication());
    return null;
  }
}

/// The title bar's word that a newer version is ready: green, or amber when this one no
/// longer works with it, with a button that restarts into it. Amber too while a version
/// this one must update to is on its way or could not be had, with a button that asks for
/// it again after a failure: someone who must update is never left with nothing said.
/// Nothing while there is none.
class UpdatePill extends StatelessWidget {
  const UpdatePill({super.key, required this.updates, required this.say});
  final Updates updates;
  final void Function(String, {bool error}) say;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: updates,
    builder: (context, _) {
      final status = updates.status;
      if (status == null) return const SizedBox.shrink();
      if (updates.requiredNotReady) {
        return _RequiredPill(updates: updates, status: status);
      }
      if (!updates.canInstall && !updates.underWay) {
        return const SizedBox.shrink();
      }
      final c = context.fg;
      final version = status.releaseVersion ?? '';
      final required = status.required_;
      final (line, soft) = required
          ? (c.amberLine, c.amberSoft)
          : (c.greenLine, c.greenSoft);
      return Padding(
        padding: const EdgeInsets.only(right: 10),
        child: Tooltip(
          message: required
              ? l10n.updateRequiredTip
              : l10n.updateReadyTip(version),
          child: Container(
            key: const ValueKey('update-pill'),
            height: heightForText(context, 28, 12.5),
            // The title bar keeps room for the app's name and the page's: in large text
            // or a long language the words shorten instead.
            constraints: largeText(context)
                ? BoxConstraints(
                    maxWidth: MediaQuery.sizeOf(context).width * .4,
                  )
                : null,
            padding: const EdgeInsets.only(left: 12, right: 5),
            decoration: BoxDecoration(
              color: soft,
              borderRadius: BorderRadius.circular(999),
              border: Border.all(color: line),
            ),
            child: Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                FgIcon(Ic.download, size: 14, color: required ? c.amber : c.fg),
                const SizedBox(width: 8),
                Flexible(
                  child: Text(
                    required
                        ? l10n.updateRequired(version)
                        : l10n.updateReady(version),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: tx(c.fg, size: 12.5, height: 1.2),
                  ),
                ),
                const SizedBox(width: 8),
                FgButton(
                  key: const ValueKey('update-restart'),
                  text: l10n.updateRestart,
                  kind: Kind.primary,
                  height: 22,
                  fontSize: 12,
                  padding: const EdgeInsets.symmetric(horizontal: 10),
                  busy: updates.underWay,
                  onTap: () async {
                    final failed = await updates.install();
                    if (failed != null) {
                      say(l10n.updateFailed(failed), error: true);
                    }
                  },
                ),
              ],
            ),
          ),
        ),
      );
    },
  );
}

/// The amber pill of a version this one must update to that is not ready yet: on its
/// way, or failed, and then why, with a button that asks for it again (none when this copy
/// cannot install itself: asking again would change nothing).
class _RequiredPill extends StatelessWidget {
  const _RequiredPill({required this.updates, required this.status});
  final Updates updates;
  final api.UiUpdate status;

  @override
  Widget build(BuildContext context) {
    final c = context.fg;
    final failed = updates.failed;
    final kind = status.failureKind;
    final tip = failed
        ? l10n.updateRequiredFailedTip(switch (kind) {
            api.UiUpdateFailure.noPackage => 'noPackage',
            api.UiUpdateFailure.disk => 'disk',
            api.UiUpdateFailure.cannotInstall => 'cannotInstall',
            _ => 'other',
          })
        : l10n.updateRequiredComingTip;
    final again = failed && kind != api.UiUpdateFailure.cannotInstall;
    return Padding(
      padding: const EdgeInsets.only(right: 10),
      child: Tooltip(
        message: tip,
        child: Container(
          key: const ValueKey('update-pill-required'),
          height: heightForText(context, 28, 12.5),
          constraints: largeText(context)
              ? BoxConstraints(maxWidth: MediaQuery.sizeOf(context).width * .4)
              : null,
          padding: EdgeInsets.only(left: 12, right: again ? 5 : 12),
          decoration: BoxDecoration(
            color: c.amberSoft,
            borderRadius: BorderRadius.circular(999),
            border: Border.all(color: c.amberLine),
          ),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              FgIcon(Ic.download, size: 14, color: c.amber),
              const SizedBox(width: 8),
              Flexible(
                child: Text(
                  l10n.updateRequired(status.releaseVersion ?? ''),
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: tx(c.fg, size: 12.5, height: 1.2),
                ),
              ),
              if (again) ...[
                const SizedBox(width: 8),
                FgButton(
                  key: const ValueKey('update-try-again'),
                  text: l10n.commonTryAgain,
                  height: 22,
                  fontSize: 12,
                  padding: const EdgeInsets.symmetric(horizontal: 10),
                  busy: updates.retrying,
                  onTap: updates.retry,
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }
}

/// What a group says, in its room page and its settings, when someone who manages it
/// raised it to rules this version does not know: the group stays here as it was then until
/// Fogata is updated. Kept with the group, it shows again after a restart, until then; with
/// a button that restarts into the newer version once one is ready.
class GroupUpdateNote extends StatelessWidget {
  const GroupUpdateNote({
    super.key,
    required this.updates,
    required this.say,
    this.short = false,
  });
  final Updates updates;
  final void Function(String, {bool error}) say;

  /// Only what not updating means, as above a call, which needs the room: the whole of it
  /// is in the group's settings.
  final bool short;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: updates,
    builder: (context, _) {
      final c = context.fg;
      return Container(
        key: const ValueKey('group-update-note'),
        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
        decoration: BoxDecoration(
          color: c.amberSoft,
          borderRadius: BorderRadius.circular(8),
          border: Border.all(color: c.amberLine),
        ),
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Padding(
              padding: const EdgeInsets.only(top: 2),
              child: FgIcon(Ic.download, size: 16, color: c.amber),
            ),
            const SizedBox(width: 10),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    l10n.groupUpdateTitle,
                    style: tx(c.amber, size: 13, weight: w600),
                  ),
                  const SizedBox(height: 2),
                  Text(
                    short ? l10n.bellGroupUpdateText : l10n.groupUpdateText,
                    style: tx(c.amber, size: 13),
                  ),
                ],
              ),
            ),
            if (updates.canInstall || updates.underWay) ...[
              const SizedBox(width: 10),
              FgButton(
                key: const ValueKey('group-update-restart'),
                text: l10n.updateRestart,
                kind: Kind.primary,
                height: 28,
                fontSize: 12,
                busy: updates.underWay,
                onTap: () async {
                  final failed = await updates.install();
                  if (failed != null) {
                    say(l10n.updateFailed(failed), error: true);
                  }
                },
              ),
            ],
          ],
        ),
      );
    },
  );
}
