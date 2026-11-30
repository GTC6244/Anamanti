// "Create your own wake word" (Settings → Wake word → Custom wake words).
//
// A guided flow for a household with no technical help: type the phrase, have each
// person say it ~30 times when prompted, talk normally for a minute, leave the room
// noisy for a minute, then the Mac trains it (about ten minutes) and the family tests
// it before switching every display over. Recording reuses the training-sample
// recorder (a tap on the existing capture path); each take is checked on the device
// and uploaded to the Core's wake-word studio (plans/WakeWordTrainingPlan.md).

import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';

import 'package:anamanti_display/src/engine/assistant_controller.dart';
import 'package:anamanti_display/src/wakeword/wake_word_client.dart';

/// Takes each person records.
const int kTakesPerPerson = 30;

/// A person may move on (or add someone else) after this many.
const int kMinTakesPerPerson = 20;

/// The recording window for one take, and the head start before the prompt.
const Duration kTakeWindow = Duration(milliseconds: 2800);
const Duration kTakeLeadIn = Duration(milliseconds: 400);

/// Length of the "talk normally" and "room noise" recordings.
const Duration kSpeechRecording = Duration(seconds: 60);
const Duration kBackgroundRecording = Duration(seconds: 60);

/// Times the test step wants to hear the new wake word.
const int kTestGoal = 5;

/// Near-misses each person says ("Okay Bruce", "Hey Brutus"), and the time given
/// for each.
const int kNearMissPrompts = 10;
const Duration kNearMissWindow = Duration(milliseconds: 2400);

enum WizardStage { phrase, takes, speech, background, training, test, done }

/// Plain-language advice for a take the device didn't like.
String takeHint(String reason) => switch (reason) {
  'too_quiet' => 'A little louder, or come a bit closer.',
  'too_early' => 'Wait until it says “now”, then say it.',
  'cut_off' => 'Say it right after “now” — the end got cut off.',
  'clipped' => 'A bit too loud. Step back a little.',
  'too_long' => 'Just the wake word on its own, please.',
  _ => 'I didn’t hear that. Try again.',
};

class WakeWordWizard extends StatefulWidget {
  const WakeWordWizard({
    super.key,
    required this.client,
    required this.assistant,
    required this.onTry,
    required this.onUse,
    required this.onRevert,
    this.progress,
    this.project,
    this.takeWindow = kTakeWindow,
    this.leadIn = kTakeLeadIn,
    this.speechLength = kSpeechRecording,
    this.backgroundLength = kBackgroundRecording,
    this.pollEvery = const Duration(seconds: 5),
    this.nearWindow = kNearMissWindow,
  });

  final WakeWordClient client;

  /// The live engine (follows restarts): its mic level and wake-word score drive
  /// the meters.
  final ValueListenable<AssistantController?> assistant;

  /// Switch this display to `word` to test it.
  final Future<void> Function(CustomWakeWord word) onTry;

  /// Keep `word` on this display (after making it the household's).
  final Future<void> Function(CustomWakeWord word) onUse;

  /// Go back to the wake word this display had before testing.
  final Future<void> Function() onRevert;

  /// Training progress pushed by the Core (the household sync's notifier).
  final ValueListenable<Map<String, dynamic>?>? progress;

  /// An existing project to continue; null starts a new one.
  final Map<String, dynamic>? project;

  final Duration takeWindow;
  final Duration leadIn;
  final Duration speechLength;
  final Duration backgroundLength;
  final Duration pollEvery;
  final Duration nearWindow;

  @override
  State<WakeWordWizard> createState() => _WakeWordWizardState();
}

class _WakeWordWizardState extends State<WakeWordWizard> {
  WizardStage _stage = WizardStage.phrase;
  final TextEditingController _phraseText = TextEditingController();
  final TextEditingController _personText = TextEditingController();

  Map<String, dynamic>? _check;
  Map<String, dynamic>? _project;
  String? _error;
  bool _busy = false;

  // Takes.
  String _person = '';
  final Map<String, int> _takes = {};
  bool _running = false;
  String _cue = '';
  String? _hint;
  bool _lastOk = false;
  int _attempt = 0;
  Future<void> _uploads = Future<void>.value();
  int _pendingUploads = 0;

  // Near-misses: who has said them, and what to say.
  final Set<String> _nearDone = {};
  List<String> _nearPhrases = const [];
  bool _nearRunning = false;
  int _nearIndex = 0;

  // Long recordings.
  DateTime? _recStarted;
  Timer? _ticker;
  int _speechIndex = 0;
  int _backgroundIndex = 0;
  int _lineIndex = 0;

  // Training + test.
  Timer? _poll;
  CustomWakeWord? _candidate;
  int _heard = 0;
  DateTime _lastHeard = DateTime.fromMillisecondsSinceEpoch(0);
  AssistantController? _listening;
  bool _testing = false;

  String get _projectId => _project?['id'] as String? ?? '';
  String get _phrase =>
      _project?['phrase'] as String? ?? _check?['phrase'] as String? ?? '';

  @override
  void initState() {
    super.initState();
    final p = widget.project;
    if (p != null) {
      _project = p;
      final takes = (p['counts']?['takes'] as Map?) ?? {};
      takes.forEach((k, v) => _takes['$k'] = (v as num).toInt());
      final state = p['state'] as String? ?? 'collecting';
      _stage = switch (state) {
        'ready' => WizardStage.test,
        'queued' ||
        'synthesizing' ||
        'featurizing' ||
        'training' ||
        'evaluating' ||
        'exporting' => WizardStage.training,
        _ => WizardStage.takes,
      };
      if (_stage == WizardStage.training) _watchTraining();
      if (_stage == WizardStage.test) unawaited(_startTest());
    }
    widget.progress?.addListener(_onProgress);
    widget.assistant.addListener(_followAssistant);
    _followAssistant();
  }

  @override
  void dispose() {
    _running = false;
    _ticker?.cancel();
    _poll?.cancel();
    widget.progress?.removeListener(_onProgress);
    widget.assistant.removeListener(_followAssistant);
    _listening?.removeListener(_onScore);
    if (_testing) widget.client.setTestMode(false);
    _phraseText.dispose();
    _personText.dispose();
    super.dispose();
  }

  void _followAssistant() {
    final next = widget.assistant.value;
    if (identical(next, _listening)) return;
    _listening?.removeListener(_onScore);
    _listening = next;
    _listening?.addListener(_onScore);
  }

  void _fail(Object e) {
    if (!mounted) return;
    setState(() {
      _busy = false;
      _error = '$e'
          .replaceFirst('AnyhowException(', '')
          .replaceAll(RegExp(r'\)$'), '');
    });
  }

  // ------------------------------------------------------------------ phrase

  Future<void> _checkPhrase() async {
    final text = _phraseText.text.trim();
    if (text.isEmpty) return;
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      final c = await widget.client.checkPhrase(text);
      if (!mounted) return;
      setState(() {
        _check = c;
        _busy = false;
      });
    } catch (e) {
      _fail(e);
    }
  }

  Future<void> _preview() async {
    try {
      await widget.client.preview(_phraseText.text.trim());
    } catch (e) {
      _fail(e);
    }
  }

  Future<void> _create() async {
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      final p = await widget.client.create(_phraseText.text.trim());
      if (!mounted) return;
      setState(() {
        _project = p;
        _busy = false;
        _stage = WizardStage.takes;
      });
    } catch (e) {
      _fail(e);
    }
  }

  // ------------------------------------------------------------------ takes

  int get _personTakes => _takes[_person] ?? 0;
  int get _totalTakes => _takes.values.fold(0, (a, b) => a + b);

  void _choosePerson() {
    final name = _personText.text.trim();
    if (name.isEmpty) return;
    setState(() {
      _person = name.toLowerCase().replaceAll(RegExp('[^a-z0-9]+'), '-');
      _takes.putIfAbsent(_person, () => 0);
      _hint = null;
    });
  }

  Future<void> _startTakes() async {
    if (_running) return;
    setState(() {
      _running = true;
      _hint = null;
      _error = null;
    });
    while (_running && mounted && _personTakes < kTakesPerPerson) {
      await _oneTake();
    }
    if (mounted) setState(() => _running = false);
  }

  Future<void> _oneTake() async {
    _attempt++;
    final index = _personTakes;
    try {
      setState(() => _cue = 'Get ready…');
      await Future<void>.delayed(const Duration(milliseconds: 900));
      if (!_running) return;
      await widget.client.startRecording(
        'take_${_projectId}_${_person}_${index}_$_attempt',
      );
      await Future<void>.delayed(widget.leadIn);
      if (!mounted) return;
      setState(() => _cue = 'Say “$_phrase” now');
      await Future<void>.delayed(widget.takeWindow - widget.leadIn);
      final r = await widget.client.stopRecording(checkTake: true);
      if (!mounted) return;
      if (r.ok) {
        setState(() {
          _takes[_person] = index + 1;
          _lastOk = true;
          _hint = null;
          _cue = 'Got it';
        });
        _queueUpload('positive', _person, index, r.path);
      } else {
        setState(() {
          _lastOk = false;
          _hint = takeHint(r.reason);
          _cue = 'Let’s try that again';
        });
      }
      await Future<void>.delayed(const Duration(milliseconds: 700));
    } catch (e) {
      _running = false;
      // Make sure the recorder is free for the next try.
      try {
        await widget.client.stopRecording(checkTake: false);
      } catch (_) {}
      _fail(e);
    }
  }

  void _queueUpload(String kind, String person, int index, String path) {
    setState(() => _pendingUploads++);
    _uploads = _uploads.then((_) async {
      try {
        final p = await widget.client.upload(
          projectId: _projectId,
          kind: kind,
          person: person,
          index: index,
          path: path,
        );
        if (mounted) setState(() => _project = p);
      } catch (e) {
        _fail(e);
      } finally {
        if (mounted) setState(() => _pendingUploads--);
      }
    });
  }

  /// Prompt the current person through the near-misses, recorded as one clip:
  /// the hardest "don't wake up" examples, in this person's own voice.
  Future<void> _recordNear() async {
    setState(() {
      _nearRunning = true;
      _error = null;
    });
    try {
      if (_nearPhrases.isEmpty) {
        final c = _check ?? await widget.client.checkPhrase(_phrase);
        _check ??= c;
        _nearPhrases = ((c['near_misses'] as List?) ?? const [])
            .cast<String>()
            .where((n) => n.contains(' '))
            .take(kNearMissPrompts)
            .toList();
      }
      await widget.client.startRecording('near_${_projectId}_$_person');
      for (var i = 0; i < _nearPhrases.length && _nearRunning; i++) {
        setState(() => _nearIndex = i);
        await Future<void>.delayed(widget.nearWindow);
      }
      final r = await widget.client.stopRecording(checkTake: false);
      if (!mounted) return;
      if (_nearRunning) {
        _queueUpload('near', _person, 0, r.path);
        setState(() => _nearDone.add(_person));
      }
    } catch (e) {
      try {
        await widget.client.stopRecording(checkTake: false);
      } catch (_) {}
      _fail(e);
    }
    if (mounted) setState(() => _nearRunning = false);
  }

  Future<void> _redoLast() async {
    final index = _personTakes - 1;
    if (index < 0 || _running) return;
    try {
      await _uploads;
      final p = await widget.client.deleteTake(_projectId, _person, index);
      if (!mounted) return;
      setState(() {
        _project = p;
        _takes[_person] = index;
        _cue = '';
      });
    } catch (e) {
      _fail(e);
    }
  }

  // ------------------------------------------------------------------ long recordings

  Future<void> _record(WizardStage stage) async {
    final speech = stage == WizardStage.speech;
    final length = speech ? widget.speechLength : widget.backgroundLength;
    setState(() {
      _error = null;
      _lineIndex = 0;
    });
    try {
      await widget.client.startRecording(
        '${speech ? 'speech' : 'background'}_${_projectId}_${speech ? _speechIndex : _backgroundIndex}',
      );
      setState(() => _recStarted = DateTime.now());
      final done = Completer<void>();
      _ticker = Timer.periodic(const Duration(milliseconds: 250), (t) {
        if (!mounted) return t.cancel();
        final elapsed = DateTime.now().difference(_recStarted!);
        setState(() => _lineIndex = elapsed.inSeconds ~/ 5);
        if (elapsed >= length && !done.isCompleted) {
          t.cancel();
          done.complete();
        }
      });
      await done.future;
      final r = await widget.client.stopRecording(checkTake: false);
      if (!mounted) return;
      final person = _person.isEmpty ? 'household' : _person;
      final index = speech ? _speechIndex++ : _backgroundIndex++;
      setState(() {
        _recStarted = null;
        _stage = speech ? WizardStage.background : WizardStage.training;
      });
      _queueUpload(speech ? 'speech' : 'background', person, index, r.path);
      if (!speech) await _train();
    } catch (e) {
      _ticker?.cancel();
      try {
        await widget.client.stopRecording(checkTake: false);
      } catch (_) {}
      setState(() => _recStarted = null);
      _fail(e);
    }
  }

  // ------------------------------------------------------------------ training

  Future<void> _train() async {
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      await _uploads;
      final p = await widget.client.train(_projectId);
      if (!mounted) return;
      setState(() {
        _project = p;
        _busy = false;
        _stage = WizardStage.training;
      });
      _watchTraining();
    } catch (e) {
      _fail(e);
    }
  }

  void _watchTraining() {
    _poll?.cancel();
    _poll = Timer.periodic(widget.pollEvery, (_) async {
      try {
        final p = await widget.client.project(_projectId);
        if (mounted) _onProject(p);
      } catch (_) {}
    });
  }

  void _onProgress() {
    final p = widget.progress?.value;
    if (p == null || p['project_id'] != _projectId) return;
    _onProject({...?_project, ...p});
  }

  void _onProject(Map<String, dynamic> p) {
    setState(() => _project = p);
    if (_stage != WizardStage.training) return;
    if (p['state'] == 'ready') {
      _poll?.cancel();
      unawaited(_startTest());
    } else if (p['state'] == 'failed' || p['state'] == 'cancelled') {
      _poll?.cancel();
    }
  }

  // ------------------------------------------------------------------ test

  Future<void> _startTest() async {
    setState(() {
      _stage = WizardStage.test;
      _busy = true;
      _error = null;
      _heard = 0;
    });
    try {
      final p = await widget.client.project(_projectId);
      final version = (p['model_version'] as num?)?.toInt() ?? 0;
      final word = await widget.client.download(_projectId, version);
      await widget.onTry(word);
      widget.client.setTestMode(true);
      _testing = true;
      if (!mounted) return;
      setState(() {
        _project = p;
        _candidate = word;
        _busy = false;
      });
    } catch (e) {
      _fail(e);
    }
  }

  /// Count a hit when the smoothed score crosses the threshold (1.5 s apart, like
  /// the device's own cooldown).
  void _onScore() {
    if (_stage != WizardStage.test || _candidate == null) return;
    final s = _listening?.state;
    if (s == null || s.wakeThreshold <= 0) return;
    final now = DateTime.now();
    if (s.wakeAvgScore >= s.wakeThreshold &&
        now.difference(_lastHeard) > const Duration(milliseconds: 1500)) {
      _lastHeard = now;
      setState(() => _heard++);
    } else {
      setState(() {});
    }
  }

  Future<void> _useEverywhere() async {
    final word = _candidate;
    if (word == null) return;
    setState(() => _busy = true);
    try {
      widget.client.setTestMode(false);
      _testing = false;
      await widget.client.activate(_projectId);
      await widget.onUse(word);
      if (mounted) setState(() => _stage = WizardStage.done);
    } catch (e) {
      _fail(e);
    }
  }

  Future<void> _recordMore() async {
    widget.client.setTestMode(false);
    _testing = false;
    await widget.onRevert();
    if (mounted) {
      setState(() {
        _candidate = null;
        _stage = WizardStage.takes;
      });
    }
  }

  Future<void> _keepOld() async {
    widget.client.setTestMode(false);
    _testing = false;
    await widget.onRevert();
    if (mounted) Navigator.of(context).pop();
  }

  // ------------------------------------------------------------------ build

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(
        title: Text(
          _phrase.isEmpty
              ? 'Create your own wake word'
              : 'Wake word: “$_phrase”',
        ),
      ),
      body: SafeArea(
        child: Padding(
          padding: const EdgeInsets.fromLTRB(24, 12, 24, 16),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _StageDots(stage: _stage),
              const SizedBox(height: 12),
              Expanded(
                child: switch (_stage) {
                  WizardStage.phrase => _phraseStep(),
                  WizardStage.takes => _takesStep(),
                  WizardStage.speech => _recordStep(WizardStage.speech),
                  WizardStage.background => _recordStep(WizardStage.background),
                  WizardStage.training => _trainingStep(),
                  WizardStage.test => _testStep(),
                  WizardStage.done => _doneStep(),
                },
              ),
              if (_error != null)
                Padding(
                  padding: const EdgeInsets.only(top: 8),
                  child: Text(
                    _error!,
                    key: const Key('ww-error'),
                    style: TextStyle(
                      color: Theme.of(context).colorScheme.error,
                    ),
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _phraseStep() {
    final theme = Theme.of(context);
    final c = _check;
    final warnings = (c?['warnings'] as List?)?.cast<String>() ?? const [];
    final ok = c?['ok'] == true;
    return ListView(
      children: [
        Text(
          'What should it listen for?',
          style: theme.textTheme.headlineSmall,
        ),
        const SizedBox(height: 8),
        const Text(
          'Pick something you’ll say on purpose but rarely by accident: a name with a '
          'greeting works well, like “Okay Brutus” or “Hey Marigold”. Three or more '
          'syllables is best.',
        ),
        const SizedBox(height: 16),
        Row(
          children: [
            Expanded(
              child: TextField(
                key: const Key('ww-phrase'),
                controller: _phraseText,
                textCapitalization: TextCapitalization.words,
                decoration: const InputDecoration(
                  labelText: 'Wake word',
                  border: OutlineInputBorder(),
                ),
                onChanged: (_) => setState(() => _check = null),
                onSubmitted: (_) => _checkPhrase(),
              ),
            ),
            const SizedBox(width: 12),
            FilledButton.tonal(
              key: const Key('ww-check'),
              onPressed: _busy ? null : _checkPhrase,
              child: const Text('Check it'),
            ),
          ],
        ),
        if (c != null) ...[
          const SizedBox(height: 16),
          for (final w in warnings)
            ListTile(
              dense: true,
              leading: const Icon(Icons.info_outline),
              title: Text(w),
            ),
          if (ok && warnings.isEmpty)
            const ListTile(
              dense: true,
              leading: Icon(Icons.check_circle, color: Colors.green),
              title: Text('That should work well.'),
            ),
          const SizedBox(height: 8),
          Row(
            children: [
              OutlinedButton.icon(
                key: const Key('ww-preview'),
                icon: const Icon(Icons.volume_up),
                label: const Text('Hear how it’s said'),
                onPressed: ok ? _preview : null,
              ),
              const Spacer(),
              FilledButton(
                key: const Key('ww-create'),
                onPressed: ok && !_busy ? _create : null,
                child: Text(warnings.isEmpty ? 'Next' : 'Use it anyway'),
              ),
            ],
          ),
        ],
      ],
    );
  }

  Widget _takesStep() {
    final theme = Theme.of(context);
    if (_person.isEmpty) {
      final people = _takes.entries.where((e) => e.value > 0).toList();
      return ListView(
        children: [
          Text('Who’s going to say it?', style: theme.textTheme.headlineSmall),
          const SizedBox(height: 8),
          Text(
            'Everyone who’ll use the wake word should record it — adults and kids. '
            'Each person says it $kTakesPerPerson times when the screen tells them to.',
          ),
          const SizedBox(height: 16),
          Row(
            children: [
              Expanded(
                child: TextField(
                  key: const Key('ww-person'),
                  controller: _personText,
                  textCapitalization: TextCapitalization.words,
                  decoration: const InputDecoration(
                    labelText: 'Name',
                    border: OutlineInputBorder(),
                  ),
                  onSubmitted: (_) => _choosePerson(),
                ),
              ),
              const SizedBox(width: 12),
              FilledButton(
                key: const Key('ww-person-go'),
                onPressed: _choosePerson,
                child: const Text('Start'),
              ),
            ],
          ),
          if (people.isNotEmpty) ...[
            const SizedBox(height: 16),
            for (final e in people)
              ListTile(
                dense: true,
                leading: const Icon(Icons.person),
                title: Text(e.key),
                trailing: Text('${e.value} takes'),
              ),
            const SizedBox(height: 8),
            Align(
              alignment: Alignment.centerRight,
              child: FilledButton(
                key: const Key('ww-takes-done'),
                onPressed: _totalTakes >= kMinTakesPerPerson
                    ? () => setState(() => _stage = WizardStage.speech)
                    : null,
                child: const Text('Everyone’s done'),
              ),
            ),
          ],
        ],
      );
    }
    final done = _personTakes >= kTakesPerPerson;
    if (done && !_nearDone.contains(_person)) return _nearStep();
    return Row(
      children: [
        Expanded(
          flex: 3,
          child: Column(
            mainAxisAlignment: MainAxisAlignment.center,
            children: [
              Text(
                done
                    ? 'All done, thank you!'
                    : (_running ? _cue : 'Ready when you are'),
                key: const Key('ww-cue'),
                textAlign: TextAlign.center,
                style: theme.textTheme.headlineMedium?.copyWith(
                  color: _cue.endsWith('now')
                      ? theme.colorScheme.primary
                      : null,
                  fontWeight: FontWeight.w600,
                ),
              ),
              const SizedBox(height: 16),
              SizedBox(
                height: 24,
                child: _hint != null
                    ? Text(
                        _hint!,
                        key: const Key('ww-hint'),
                        style: theme.textTheme.titleMedium,
                      )
                    : (_lastOk && _running
                          ? const Icon(Icons.check_circle, color: Colors.green)
                          : null),
              ),
              const SizedBox(height: 16),
              _MicMeter(assistant: widget.assistant),
              const SizedBox(height: 24),
              if (!done)
                FilledButton.icon(
                  key: const Key('ww-takes-go'),
                  icon: Icon(_running ? Icons.pause : Icons.mic),
                  label: Text(
                    _running
                        ? 'Pause'
                        : (_personTakes == 0 ? 'Begin' : 'Keep going'),
                  ),
                  onPressed: _running
                      ? () => setState(() => _running = false)
                      : _startTakes,
                ),
            ],
          ),
        ),
        const SizedBox(width: 24),
        Expanded(
          flex: 2,
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                _personText.text.isEmpty ? _person : _personText.text,
                style: theme.textTheme.titleLarge,
              ),
              const SizedBox(height: 8),
              LinearProgressIndicator(
                value: _personTakes / kTakesPerPerson,
                minHeight: 10,
              ),
              const SizedBox(height: 6),
              Text(
                '$_personTakes of $kTakesPerPerson',
                key: const Key('ww-count'),
              ),
              const SizedBox(height: 12),
              const Text(
                'Mix it up: some close, some across the room, some quiet, some loud, '
                'some fast. That’s what makes it work in real life.',
              ),
              const Spacer(),
              if (_personTakes > 0 && !_running)
                TextButton.icon(
                  key: const Key('ww-redo'),
                  icon: const Icon(Icons.undo),
                  label: const Text('Redo the last one'),
                  onPressed: _redoLast,
                ),
              if (_personTakes >= kMinTakesPerPerson && !_running)
                FilledButton.tonal(
                  key: const Key('ww-next-person'),
                  onPressed: () => setState(() {
                    _person = '';
                    _personText.clear();
                  }),
                  child: const Text('Next person'),
                ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _nearStep() {
    final theme = Theme.of(context);
    final saying = _nearRunning && _nearPhrases.isNotEmpty;
    return Column(
      mainAxisAlignment: MainAxisAlignment.center,
      children: [
        Text(
          saying
              ? 'Say “${_cap(_nearPhrases[_nearIndex])}”'
              : 'Now some that shouldn’t wake it',
          key: const Key('ww-near-cue'),
          textAlign: TextAlign.center,
          style: theme.textTheme.headlineMedium?.copyWith(
            fontWeight: FontWeight.w600,
          ),
        ),
        const SizedBox(height: 12),
        Text(
          saying
              ? '${_nearIndex + 1} of ${_nearPhrases.length}'
              : 'These sound a bit like “$_phrase”. Saying them teaches it to tell the '
                    'difference. About half a minute.',
          textAlign: TextAlign.center,
        ),
        const SizedBox(height: 16),
        _MicMeter(assistant: widget.assistant),
        const SizedBox(height: 24),
        if (!_nearRunning)
          FilledButton.icon(
            key: const Key('ww-near-go'),
            icon: const Icon(Icons.mic),
            label: const Text('Begin'),
            onPressed: _recordNear,
          ),
      ],
    );
  }

  static String _cap(String s) =>
      s.isEmpty ? s : s[0].toUpperCase() + s.substring(1);

  Widget _recordStep(WizardStage stage) {
    final theme = Theme.of(context);
    final speech = stage == WizardStage.speech;
    final lines =
        (_check?['read_aloud'] as List?)?.cast<String>() ?? const <String>[];
    final recording = _recStarted != null;
    final length = speech ? widget.speechLength : widget.backgroundLength;
    final left = recording
        ? length - DateTime.now().difference(_recStarted!)
        : length;
    return Column(
      mainAxisAlignment: MainAxisAlignment.center,
      children: [
        Text(
          speech
              ? 'Now just talk for a minute'
              : 'Last step: your room’s everyday sounds',
          style: theme.textTheme.headlineSmall,
          textAlign: TextAlign.center,
        ),
        const SizedBox(height: 8),
        Text(
          speech
              ? 'Chat normally, or read the lines below out loud. This teaches it what '
                    'not to wake up for. Don’t say “$_phrase” on its own.'
              : 'Turn on the TV or music, or just carry on as usual for a minute. Nobody '
                    'needs to say the wake word.',
          textAlign: TextAlign.center,
        ),
        const SizedBox(height: 24),
        if (speech && recording && lines.isNotEmpty)
          Text(
            lines[_lineIndex % lines.length],
            key: const Key('ww-line'),
            textAlign: TextAlign.center,
            style: theme.textTheme.headlineMedium,
          ),
        const SizedBox(height: 16),
        _MicMeter(assistant: widget.assistant),
        const SizedBox(height: 16),
        if (recording)
          Text(
            '${left.inSeconds.clamp(0, 999)} seconds left',
            key: const Key('ww-countdown'),
            style: theme.textTheme.titleLarge,
          )
        else
          FilledButton.icon(
            key: const Key('ww-record'),
            icon: const Icon(Icons.fiber_manual_record),
            label: const Text('Start'),
            onPressed: () => _record(stage),
          ),
      ],
    );
  }

  Widget _trainingStep() {
    final theme = Theme.of(context);
    final p = _project ?? const {};
    final state = p['state'] as String? ?? 'queued';
    final failed = state == 'failed' || state == 'cancelled';
    final progress = (p['progress'] as num?)?.toDouble() ?? 0;
    return Column(
      mainAxisAlignment: MainAxisAlignment.center,
      children: [
        Text(
          failed ? 'Training didn’t finish' : 'Teaching your Mac “$_phrase”',
          style: theme.textTheme.headlineSmall,
        ),
        const SizedBox(height: 16),
        if (!failed) ...[
          LinearProgressIndicator(
            value: progress > 0 ? progress : null,
            minHeight: 10,
          ),
          const SizedBox(height: 8),
          Text(
            (p['stage'] as String?)?.isNotEmpty == true
                ? p['stage'] as String
                : 'Getting started',
            key: const Key('ww-stage'),
          ),
          const SizedBox(height: 16),
          const Text(
            'This takes about ten minutes. You can leave this screen — a message will '
            'pop up when it’s ready to test.',
            textAlign: TextAlign.center,
          ),
        ] else ...[
          Text(
            p['error'] as String? ?? 'It was stopped.',
            textAlign: TextAlign.center,
          ),
          const SizedBox(height: 16),
          Row(
            mainAxisAlignment: MainAxisAlignment.center,
            children: [
              OutlinedButton(
                onPressed: () => setState(() => _stage = WizardStage.takes),
                child: const Text('Record more'),
              ),
              const SizedBox(width: 12),
              FilledButton(
                key: const Key('ww-retry'),
                onPressed: _busy ? null : _train,
                child: const Text('Try again'),
              ),
            ],
          ),
        ],
      ],
    );
  }

  Widget _testStep() {
    final theme = Theme.of(context);
    final word = _candidate;
    if (word == null) {
      return const Center(child: CircularProgressIndicator());
    }
    final weak = word.quality == 'weak';
    return Row(
      children: [
        Expanded(
          child: Column(
            mainAxisAlignment: MainAxisAlignment.center,
            children: [
              Text('Try it out', style: theme.textTheme.headlineSmall),
              const SizedBox(height: 8),
              Text(
                'Say “${word.phrase}” from wherever you usually would.',
                textAlign: TextAlign.center,
              ),
              const SizedBox(height: 24),
              Text(
                _heard == 0 ? 'Listening…' : 'Heard it! ($_heard)',
                key: const Key('ww-heard'),
                style: theme.textTheme.headlineMedium?.copyWith(
                  color: _heard > 0 ? Colors.green : null,
                ),
              ),
              const SizedBox(height: 16),
              _ScoreMeter(assistant: widget.assistant),
              if (weak) ...[
                const SizedBox(height: 16),
                const Text(
                  'It may miss you sometimes. Recording more takes (from more people) '
                  'will help.',
                  textAlign: TextAlign.center,
                ),
              ],
            ],
          ),
        ),
        const SizedBox(width: 24),
        SizedBox(
          width: 260,
          child: Column(
            mainAxisAlignment: MainAxisAlignment.center,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              FilledButton(
                key: const Key('ww-use'),
                onPressed: _busy ? null : _useEverywhere,
                child: Text(
                  _heard >= kTestGoal
                      ? 'Use it on all displays'
                      : 'Use it anyway',
                ),
              ),
              const SizedBox(height: 12),
              OutlinedButton(
                key: const Key('ww-record-more'),
                onPressed: _busy ? null : _recordMore,
                child: const Text('Record more and retrain'),
              ),
              const SizedBox(height: 12),
              TextButton(
                key: const Key('ww-keep-old'),
                onPressed: _busy ? null : _keepOld,
                child: const Text('Keep the old wake word'),
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _doneStep() {
    final theme = Theme.of(context);
    return Column(
      mainAxisAlignment: MainAxisAlignment.center,
      children: [
        const Icon(Icons.check_circle, size: 64, color: Colors.green),
        const SizedBox(height: 16),
        Text(
          'Say “$_phrase” to wake me up',
          style: theme.textTheme.headlineSmall,
        ),
        const SizedBox(height: 8),
        const Text('Your other displays will switch over in a moment.'),
        const SizedBox(height: 24),
        FilledButton(
          key: const Key('ww-finish'),
          onPressed: () => Navigator.of(context).pop(),
          child: const Text('Done'),
        ),
      ],
    );
  }
}

/// Where the household is in the flow.
class _StageDots extends StatelessWidget {
  const _StageDots({required this.stage});

  final WizardStage stage;

  static const _labels = ['Name', 'Say it', 'Talk', 'Room', 'Train', 'Test'];

  @override
  Widget build(BuildContext context) {
    final at = stage.index.clamp(0, _labels.length);
    final primary = Theme.of(context).colorScheme.primary;
    return Row(
      mainAxisAlignment: MainAxisAlignment.center,
      children: [
        for (var i = 0; i < _labels.length; i++) ...[
          Icon(
            i < at
                ? Icons.check_circle
                : (i == at ? Icons.circle : Icons.circle_outlined),
            size: 16,
            color: i <= at ? primary : Theme.of(context).disabledColor,
          ),
          const SizedBox(width: 4),
          Text(_labels[i], style: Theme.of(context).textTheme.labelMedium),
          if (i < _labels.length - 1) const SizedBox(width: 16),
        ],
      ],
    );
  }
}

/// The live mic level, so it's clear the display is hearing you.
class _MicMeter extends StatelessWidget {
  const _MicMeter({required this.assistant});

  final ValueListenable<AssistantController?> assistant;

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder<AssistantController?>(
      valueListenable: assistant,
      builder: (context, c, _) {
        if (c == null) return const SizedBox(height: 12);
        return AnimatedBuilder(
          animation: c,
          builder: (context, _) {
            final rms = c.state.micLevel;
            final db = rms > 0 ? 20 * math.log(rms) / math.ln10 : -60.0;
            return SizedBox(
              width: 320,
              child: ClipRRect(
                borderRadius: BorderRadius.circular(6),
                child: LinearProgressIndicator(
                  value: ((db + 60) / 60).clamp(0.0, 1.0),
                  minHeight: 12,
                ),
              ),
            );
          },
        );
      },
    );
  }
}

/// The new wake word's live score against its threshold.
class _ScoreMeter extends StatelessWidget {
  const _ScoreMeter({required this.assistant});

  final ValueListenable<AssistantController?> assistant;

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder<AssistantController?>(
      valueListenable: assistant,
      builder: (context, c, _) {
        if (c == null) return const SizedBox(height: 16);
        return AnimatedBuilder(
          animation: c,
          builder: (context, _) {
            final s = c.state;
            final over =
                s.wakeAvgScore >= s.wakeThreshold && s.wakeThreshold > 0;
            return SizedBox(
              width: 320,
              child: Stack(
                children: [
                  ClipRRect(
                    borderRadius: BorderRadius.circular(6),
                    child: LinearProgressIndicator(
                      value: s.wakeScore.clamp(0.0, 1.0),
                      minHeight: 16,
                      color: over ? Colors.green : null,
                    ),
                  ),
                  if (s.wakeThreshold > 0)
                    Positioned(
                      left: 320 * s.wakeThreshold.clamp(0.0, 1.0) - 1.5,
                      child: Container(
                        width: 3,
                        height: 16,
                        color: Colors.white,
                      ),
                    ),
                ],
              ),
            );
          },
        );
      },
    );
  }
}
