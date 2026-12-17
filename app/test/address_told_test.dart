// At the first group made or joined, the person is told once that its members see this
// device's address.

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/app_state.dart';
import 'package:fogata/src/l10n.dart';
import 'package:fogata/src/rust/frb_generated.dart';

/// The core's side: groups are made; what else is asked fails as with no core.
class FakeCore implements RustLibApi {
  var made = 0;

  @override
  Future<String> crateApiAppCreateGroup({
    required String name,
    required int icon,
    required List<String> friends,
  }) async => 'g${++made}';

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: FakeCore()));

  test('the first group says who sees the address, once', () async {
    final state = AppState('/nonexistent/fogata-address-test');
    expect(state.prefs.addressTold, isFalse);
    await state.createGroup('Sunday ride', 0, const []);
    expect(state.toasts.list.map((t) => t.text), [l10n.appMembersSeeAddress]);
    expect(state.toasts.list.single.long, isTrue);
    expect(state.prefs.addressTold, isTrue);
    await state.createGroup('Book club', 1, const []);
    expect(
      state.toasts.list.where((t) => t.text == l10n.appMembersSeeAddress),
      hasLength(1),
    );
    state.toasts.dispose();
  });
}
