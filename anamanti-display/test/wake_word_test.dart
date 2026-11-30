import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/rust/api/engine.dart'
    show WakeWordChannelConfig, WakeWordPush;
import 'package:anamanti_display/src/settings/app_settings.dart';
import 'package:anamanti_display/src/ui/wakeword/wake_word_studio_screen.dart';
import 'package:anamanti_display/src/ui/wakeword/wake_word_wizard.dart';
import 'package:anamanti_display/src/wakeword/wake_word_client.dart';
import 'package:anamanti_display/src/wakeword/wake_word_sync.dart';

const _brutus = CustomWakeWord(
  modelName: 'custom_okay_brutus_v1',
  id: 'okay_brutus-abc',
  phrase: 'Okay Brutus',
  version: 1,
  threshold: 0.62,
  activeThreshold: 0.77,
);

class FakeWakeWordClient implements WakeWordClient {
  /// Verdicts for successive takes; once used up every take is fine.
  final List<String> takeVerdicts = [];
  final List<Map<String, Object>> uploads = [];
  final List<String?> activated = [];
  final List<bool> testMode = [];
  String projectState = 'collecting';
  int downloads = 0;
  List<CustomWakeWord> installedWords = [];
  int _rec = 0;

  Map<String, dynamic> _project() => {
    'id': 'okay_brutus-abc',
    'phrase': 'Okay Brutus',
    'state': projectState,
    'stage': projectState == 'training' ? 'Training your wake word' : '',
    'progress': 0.5,
    'model_version': projectState == 'ready' ? 1 : 0,
    'counts': {'takes': <String, int>{}},
  };

  @override
  Future<Map<String, dynamic>> checkPhrase(String phrase) async => {
    'phrase': 'Okay Brutus',
    'ok': phrase.trim().isNotEmpty,
    'warnings': phrase.trim().split(' ').length < 2
        ? ['A single word is easy to say by accident.']
        : <String>[],
    'read_aloud': ['Then she said "Okay but" and walked out of the room.'],
    'near_misses': ['okay', 'okay bruce', 'hey brutus'],
  };

  @override
  Future<void> preview(String phrase) async {}

  @override
  Future<Map<String, dynamic>> create(String phrase) async => _project();

  @override
  Future<String> startRecording(String stem) async => '/tmp/${_rec++}.wav';

  @override
  Future<TakeResult> stopRecording({required bool checkTake}) async {
    final reason = checkTake && takeVerdicts.isNotEmpty
        ? takeVerdicts.removeAt(0)
        : '';
    return TakeResult(
      ok: reason.isEmpty,
      reason: reason,
      path: '/tmp/take.wav',
    );
  }

  @override
  Future<Map<String, dynamic>> upload({
    required String projectId,
    required String kind,
    required String person,
    required int index,
    required String path,
  }) async {
    uploads.add({'kind': kind, 'person': person, 'index': index});
    return _project();
  }

  @override
  Future<Map<String, dynamic>> deleteTake(
    String p,
    String person,
    int index,
  ) async => _project();

  @override
  Future<Map<String, dynamic>> train(String projectId) async {
    projectState = 'training';
    return _project();
  }

  @override
  Future<Map<String, dynamic>> cancel(String projectId) async => _project();

  @override
  Future<Map<String, dynamic>> project(String projectId) async => _project();

  @override
  Future<List<Map<String, dynamic>>> projects() async => [_project()];

  @override
  Future<CustomWakeWord> download(String id, int version) async {
    downloads++;
    installedWords = [_brutus];
    return _brutus;
  }

  @override
  Future<void> activate(String? id) async => activated.add(id);

  @override
  Future<void> delete(String projectId) async {}

  @override
  Future<List<CustomWakeWord>> installed() async => installedWords;

  @override
  void setTestMode(bool on) => testMode.add(on);
}

void main() {
  group('applyWakeWord', () {
    test(
      'a custom word brings its thresholds; leaving it restores defaults',
      () {
        const s = AppSettings(threshold: 0.45, activeThreshold: 0.7);
        final custom = applyWakeWord(s, _brutus);
        expect(custom.wakeWord, 'custom_okay_brutus_v1');
        expect(custom.threshold, 0.62);
        expect(custom.activeThreshold, 0.77);
        final back = applyWakeWord(custom, null);
        expect(back.wakeWord, kBuiltInWakeWord);
        expect(back.threshold, 0.5);
        // A built-in word keeps the display's own tuning.
        expect(applyWakeWord(s, null).threshold, 0.45);
      },
    );

    test('labels', () {
      expect(wakeWordLabel('custom_okay_brutus_v1', [_brutus]), 'Okay Brutus');
      expect(wakeWordLabel('hey_jarvis', const []), 'Hey Jarvis');
    });
  });

  group('WakeWordSync', () {
    late FakeWakeWordClient client;
    late AppSettings settings;
    late StreamController<WakeWordPush> pushes;
    late WakeWordSync sync;

    setUp(() {
      client = FakeWakeWordClient();
      settings = const AppSettings();
      pushes = StreamController<WakeWordPush>();
      sync = WakeWordSync(
        config: WakeWordChannelConfig(
          orchestratorKey: '',
          discoveryTimeoutSecs: BigInt.zero,
          deviceId: 'd',
          deviceName: 'Kitchen',
        ),
        client: client,
        settings: () => settings,
        apply: (next) async => settings = next,
        startChannel: (_) => pushes.stream,
      );
    });

    tearDown(() {
      sync.dispose();
      // Not awaited: a stream nobody listened to never finishes closing.
      unawaited(pushes.close());
    });

    test('downloads and switches to the household wake word', () async {
      await sync.follow({'id': 'okay_brutus-abc', 'version': 1});
      expect(client.downloads, 1);
      expect(settings.wakeWord, 'custom_okay_brutus_v1');
      expect(settings.threshold, 0.62);
      // Already installed and in use: nothing more to do.
      await sync.follow({'id': 'okay_brutus-abc', 'version': 1});
      expect(client.downloads, 1);
    });

    test('goes back to the built-in word when the household does', () async {
      settings = applyWakeWord(settings, _brutus);
      await sync.follow({'id': null});
      expect(settings.wakeWord, kBuiltInWakeWord);
    });

    test('a display that chose its own wake word is left alone', () async {
      settings = const AppSettings(followHouseholdWakeWord: false);
      await sync.follow({'id': 'okay_brutus-abc', 'version': 1});
      expect(settings.wakeWord, 'hey_jarvis');
      expect(client.downloads, 0);
    });

    test('progress pushes reach the wizard', () async {
      sync.start();
      pushes.add(
        const WakeWordPush(
          kind: 'progress',
          json: '{"project_id":"p","progress":0.4}',
        ),
      );
      await Future<void>.delayed(Duration.zero);
      expect(sync.progress.value!['progress'], 0.4);
    });
  });

  group('WakeWordWizard', () {
    late FakeWakeWordClient client;
    late ValueNotifier<AssistantController?> assistant;
    final tried = <CustomWakeWord>[];
    final used = <CustomWakeWord>[];

    setUp(() {
      client = FakeWakeWordClient();
      assistant = ValueNotifier(null);
      tried.clear();
      used.clear();
    });

    Future<void> pump(
      WidgetTester tester, {
      Map<String, dynamic>? project,
    }) async {
      tester.view.physicalSize = const Size(1280, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        MaterialApp(
          home: WakeWordWizard(
            client: client,
            assistant: assistant,
            project: project,
            onTry: (w) async => tried.add(w),
            onUse: (w) async => used.add(w),
            onRevert: () async {},
            takeWindow: const Duration(milliseconds: 100),
            leadIn: const Duration(milliseconds: 20),
            speechLength: const Duration(seconds: 1),
            backgroundLength: const Duration(seconds: 1),
            pollEvery: const Duration(milliseconds: 200),
            nearWindow: const Duration(milliseconds: 100),
          ),
        ),
      );
    }

    testWidgets('checks the phrase, then asks who is recording', (
      tester,
    ) async {
      await pump(tester);
      await tester.enterText(find.byKey(const Key('ww-phrase')), 'brutus');
      await tester.tap(find.byKey(const Key('ww-check')));
      await tester.pump();
      expect(find.textContaining('single word'), findsOneWidget);
      expect(find.text('Use it anyway'), findsOneWidget);

      await tester.enterText(find.byKey(const Key('ww-phrase')), 'okay brutus');
      await tester.tap(find.byKey(const Key('ww-check')));
      await tester.pump();
      expect(find.text('That should work well.'), findsOneWidget);
      await tester.tap(find.byKey(const Key('ww-create')));
      await tester.pump();
      expect(find.text('Who’s going to say it?'), findsOneWidget);
    });

    testWidgets('prompts takes, explains a bad one, and uploads good ones', (
      tester,
    ) async {
      await pump(
        tester,
        project: {
          'id': 'okay_brutus-abc',
          'phrase': 'Okay Brutus',
          'state': 'collecting',
        },
      );
      client.takeVerdicts.add('too_quiet');
      await tester.enterText(find.byKey(const Key('ww-person')), 'Ana');
      await tester.tap(find.byKey(const Key('ww-person-go')));
      await tester.pump();
      await tester.tap(find.byKey(const Key('ww-takes-go')));
      // First take: get ready, record, rejected.
      await tester.pump(const Duration(milliseconds: 950));
      expect(find.text('Say “Okay Brutus” now'), findsOneWidget);
      await tester.pump(const Duration(milliseconds: 150));
      expect(
        find.text('A little louder, or come a bit closer.'),
        findsOneWidget,
      );
      // Two more takes, both fine.
      for (var i = 0; i < 2; i++) {
        await tester.pump(const Duration(milliseconds: 700));
        await tester.pump(const Duration(milliseconds: 1100));
      }
      await tester.tap(find.byKey(const Key('ww-takes-go'))); // pause
      await tester.pump(const Duration(seconds: 3));
      expect(find.text('2 of $kTakesPerPerson'), findsOneWidget);
      expect(client.uploads.map((u) => u['index']), [0, 1]);
      expect(
        client.uploads.every(
          (u) => u['kind'] == 'positive' && u['person'] == 'ana',
        ),
        isTrue,
      );
    });

    testWidgets('after their takes, each person says the near-misses', (
      tester,
    ) async {
      await pump(
        tester,
        project: {
          'id': 'okay_brutus-abc',
          'phrase': 'Okay Brutus',
          'state': 'collecting',
          'counts': {
            'takes': {'ana': kTakesPerPerson},
          },
        },
      );
      await tester.enterText(find.byKey(const Key('ww-person')), 'Ana');
      await tester.tap(find.byKey(const Key('ww-person-go')));
      await tester.pump();
      expect(find.text('Now some that shouldn’t wake it'), findsOneWidget);
      await tester.tap(find.byKey(const Key('ww-near-go')));
      await tester.pump();
      await tester.pump();
      // Two-word near-misses only.
      expect(find.text('Say “Okay bruce”'), findsOneWidget);
      await tester.pump(const Duration(milliseconds: 120));
      expect(find.text('Say “Hey brutus”'), findsOneWidget);
      await tester.pump(const Duration(milliseconds: 120));
      await tester.pump();
      expect(client.uploads.single, {
        'kind': 'near',
        'person': 'ana',
        'index': 0,
      });
      expect(find.text('All done, thank you!'), findsOneWidget);
    });

    testWidgets(
      'training leads to a test, and using it activates it everywhere',
      (tester) async {
        client.projectState = 'training';
        await pump(
          tester,
          project: {
            'id': 'okay_brutus-abc',
            'phrase': 'Okay Brutus',
            'state': 'training',
          },
        );
        expect(find.text('Teaching your Mac “Okay Brutus”'), findsOneWidget);
        client.projectState = 'ready';
        await tester.pump(const Duration(milliseconds: 250));
        await tester.pump();
        await tester.pump();
        expect(find.text('Try it out'), findsOneWidget);
        expect(tried.single.modelName, 'custom_okay_brutus_v1');
        expect(client.testMode, [true]);

        await tester.tap(find.byKey(const Key('ww-use')));
        await tester.pump();
        await tester.pump();
        expect(client.activated, ['okay_brutus-abc']);
        expect(used.single.phrase, 'Okay Brutus');
        expect(find.text('Say “Okay Brutus” to wake me up'), findsOneWidget);
        expect(client.testMode.last, false);
      },
    );
  });

  testWidgets('studio lists wake words and toggles following', (tester) async {
    tester.view.physicalSize = const Size(1280, 800);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final client = FakeWakeWordClient()..projectState = 'ready';
    var settings = const AppSettings();
    await tester.pumpWidget(
      MaterialApp(
        home: WakeWordStudioScreen(
          client: client,
          assistant: ValueNotifier(null),
          settings: () => settings,
          apply: (next) async => settings = next,
        ),
      ),
    );
    await tester.pump();
    expect(find.text('Okay Brutus'), findsOneWidget);
    expect(find.text('Ready'), findsOneWidget);
    expect(find.text('“Hey Jarvis”'), findsOneWidget);
    await tester.tap(find.byKey(const Key('ww-follow')));
    await tester.pump();
    expect(settings.followHouseholdWakeWord, isFalse);

    await tester.tap(find.text('Use on all displays'));
    await tester.pump();
    await tester.pump();
    expect(client.activated, ['okay_brutus-abc']);
    expect(settings.wakeWord, 'custom_okay_brutus_v1');
    expect(settings.followHouseholdWakeWord, isTrue);
  });
}
