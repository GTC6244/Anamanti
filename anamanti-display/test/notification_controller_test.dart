// Tests for the proactive-notification controller (Approach A, visual-only).

import 'dart:async';

import 'package:anamanti_display/src/engine/notification_controller.dart';
import 'package:anamanti_display/src/rust/api/engine.dart';
import 'package:flutter_test/flutter_test.dart';

NotifyConfig _config() => NotifyConfig(
  orchestratorKey: '',
  discoveryTimeoutSecs: BigInt.zero,
  deviceId: 'test',
  deviceName: 'Test Device',
  roomMode: 'bedroom',
);

NotifyEvent _event(String id, {String priority = 'info', String items = ''}) =>
    NotifyEvent(
      kind: 'notification',
      id: id,
      priority: priority,
      title: 'T $id',
      body: 'B $id',
      itemsJson: items,
      quietUntilMs: 0,
    );

NotifyEvent _quiet(int untilMs) => NotifyEvent(
  kind: 'quiet_time',
  id: '',
  priority: '',
  title: '',
  body: '',
  itemsJson: '',
  quietUntilMs: untilMs,
);

void main() {
  test('surfaces the latest pushed notification', () {
    final controller = StreamController<NotifyEvent>.broadcast();
    addTearDown(controller.close);
    final c = NotificationController(
      config: _config(),
      startChannel: (_) => controller.stream,
      autoDismiss: Duration.zero, // no auto-dismiss for this test
    )..start();
    addTearDown(c.dispose);

    var notified = 0;
    c.addListener(() => notified++);

    expect(c.current, isNull);
    controller.add(_event('1'));
    // The stream delivers asynchronously; pump the microtask queue.
    return Future<void>.delayed(Duration.zero, () {
      expect(c.current?.id, '1');
      expect(notified, 1);
      controller.add(_event('2'));
      return Future<void>.delayed(Duration.zero, () {
        expect(c.current?.id, '2');
      });
    });
  });

  test('manual dismiss clears the current notification', () async {
    final controller = StreamController<NotifyEvent>.broadcast();
    addTearDown(controller.close);
    final c = NotificationController(
      config: _config(),
      startChannel: (_) => controller.stream,
      autoDismiss: Duration.zero,
    )..start();
    addTearDown(c.dispose);

    controller.add(_event('1'));
    await Future<void>.delayed(Duration.zero);
    expect(c.current, isNotNull);

    c.dismiss();
    expect(c.current, isNull);
  });

  // Issue #213: do not disturb is decided on the Core (it holds banners and sends one
  // summary), so the display shows whatever arrives — there is no display-side hold.
  test(
    'a "While you were busy" summary expands on tap, then dismisses',
    () async {
      final controller = StreamController<NotifyEvent>.broadcast();
      addTearDown(controller.close);
      final c = NotificationController(
        config: _config(),
        startChannel: (_) => controller.stream,
        autoDismiss: Duration.zero,
        summaryDismiss: Duration.zero,
      )..start();
      addTearDown(c.dispose);

      controller.add(
        _event(
          's-1',
          items:
              '[{"id":"1","priority":"info","title":"Parcel","body":"At the door","at_ms":1700000000000},'
              '{"id":"2","priority":"reminder","title":"Bins","body":""}]',
        ),
      );
      await Future<void>.delayed(Duration.zero);
      expect(c.isSummary, isTrue);
      expect(c.heldItems.map((i) => i.title), ['Parcel', 'Bins']);
      expect(c.heldItems.first.at, isNotNull);
      expect(c.expanded, isFalse);
      c.tap();
      expect(c.expanded, isTrue, reason: 'a tap opens the list');
      expect(c.current, isNotNull);
      c.tap();
      expect(c.current, isNull, reason: 'a second tap dismisses');
      expect(c.heldItems, isEmpty);

      // An ordinary banner dismisses on the first tap.
      controller.add(_event('3'));
      await Future<void>.delayed(Duration.zero);
      expect(c.isSummary, isFalse);
      c.tap();
      expect(c.current, isNull);
    },
  );

  test(
    'every banner that arrives shows (alerts during do not disturb too)',
    () async {
      final controller = StreamController<NotifyEvent>.broadcast();
      addTearDown(controller.close);
      final c = NotificationController(
        config: _config(),
        startChannel: (_) => controller.stream,
        autoDismiss: Duration.zero,
      )..start();
      addTearDown(c.dispose);
      controller.add(_event('a', priority: 'alert'));
      await Future<void>.delayed(Duration.zero);
      expect(c.current?.priority, 'alert');
    },
  );

  test(
    'the household quiet time goes to its callback, not the banner',
    () async {
      final controller = StreamController<NotifyEvent>.broadcast();
      addTearDown(controller.close);
      final got = <DateTime?>[];
      final c = NotificationController(
        config: _config(),
        startChannel: (_) => controller.stream,
        autoDismiss: Duration.zero,
        onQuietTime: got.add,
      )..start();
      addTearDown(c.dispose);
      controller.add(_quiet(1700000000000));
      controller.add(_quiet(0));
      await Future<void>.delayed(Duration.zero);
      expect(got, [DateTime.fromMillisecondsSinceEpoch(1700000000000), null]);
      expect(c.current, isNull);
    },
  );

  const summaryItems =
      '[{"id":"1","priority":"info","title":"Parcel","body":"","at_ms":1}]';

  test(
    'banners wait behind a summary; an alert jumps in front of it',
    () async {
      final controller = StreamController<NotifyEvent>.broadcast();
      addTearDown(controller.close);
      final c = NotificationController(
        config: _config(),
        startChannel: (_) => controller.stream,
        autoDismiss: Duration.zero,
        summaryDismiss: Duration.zero,
      )..start();
      addTearDown(c.dispose);

      // The Core sends the summary and the new banner back to back.
      controller.add(_event('s', items: summaryItems));
      controller.add(_event('n1'));
      await Future<void>.delayed(Duration.zero);
      expect(c.current?.id, 's', reason: 'the summary stays up');
      expect(c.pendingCount, 1);

      // An alert shows at once; the summary comes back after it.
      controller.add(_event('a', priority: 'alert'));
      await Future<void>.delayed(Duration.zero);
      expect(c.current?.id, 'a');
      expect(c.alertShowing, isTrue);
      // Ordinary banners don't cover an alert either.
      controller.add(_event('n2'));
      await Future<void>.delayed(Duration.zero);
      expect(c.current?.id, 'a');

      c.dismiss();
      expect(c.current?.id, 's');
      expect(c.alertShowing, isFalse);
      c.dismiss();
      expect(c.current?.id, 'n1');
      // An ordinary banner is still replaced by the next ordinary one.
      c.dismiss();
      expect(c.current?.id, 'n2');
      c.dismiss();
      expect(c.current, isNull);
    },
  );

  test('with an older Core (no quiet-time push) banners wait while in DND; '
      'a current Core turns that off', () async {
    final controller = StreamController<NotifyEvent>.broadcast();
    addTearDown(controller.close);
    final c = NotificationController(
      config: _config(),
      startChannel: (_) => controller.stream,
      autoDismiss: Duration.zero,
    )..start();
    addTearDown(c.dispose);

    c.setInDnd(true);
    controller.add(_event('1'));
    controller.add(_event('2', priority: 'alert'));
    await Future<void>.delayed(Duration.zero);
    expect(c.current?.id, '2', reason: 'an alert never waits');
    c.dismiss();
    expect(c.current, isNull, reason: 'held while in DND');
    expect(c.pendingCount, 1);
    c.setInDnd(false);
    expect(c.current?.id, '1', reason: 'released when DND ends');
    c.dismiss();

    // Bounded: only the newest few wait.
    c.setInDnd(true);
    for (var i = 0; i < NotificationController.maxPending + 3; i++) {
      controller.add(_event('h$i'));
    }
    await Future<void>.delayed(Duration.zero);
    expect(c.pendingCount, NotificationController.maxPending);

    // A current Core announces itself with the quiet time: it holds banners itself,
    // so whatever waited here shows and nothing more is held.
    controller.add(_quiet(0));
    await Future<void>.delayed(Duration.zero);
    expect(c.coreRoutesDnd, isTrue);
    expect(c.current?.id, 'h3');
    c.dismiss();
    expect(c.current?.id, 'h4');
  });

  test('bad summary JSON reads as an ordinary banner', () {
    expect(HeldNotification.parseAll('nope'), isEmpty);
    expect(HeldNotification.parseAll('{"a":1}'), isEmpty);
    expect(HeldNotification.parseAll(''), isEmpty);
  });

  test('auto-dismiss clears after the configured delay', () {
    return fakeAsyncTest();
  });
}

/// Uses a real timer window rather than FakeAsync to keep the dependency surface
/// minimal: a short auto-dismiss and a slightly longer wait.
Future<void> fakeAsyncTest() async {
  final controller = StreamController<NotifyEvent>.broadcast();
  addTearDown(controller.close);
  final c = NotificationController(
    config: _config(),
    startChannel: (_) => controller.stream,
    autoDismiss: const Duration(milliseconds: 20),
  )..start();
  addTearDown(c.dispose);

  controller.add(_event('1'));
  await Future<void>.delayed(Duration.zero);
  expect(c.current, isNotNull);

  await Future<void>.delayed(const Duration(milliseconds: 40));
  expect(c.current, isNull, reason: 'auto-dismiss should have fired');
}
