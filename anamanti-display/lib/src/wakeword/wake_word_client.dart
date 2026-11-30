// Custom wake words on the display (plans/WakeWordTrainingPlan.md): the data types
// and the client the wizard and the household sync use to talk to the Core's
// wake-word studio. The client is an interface so widget tests run with a fake.

import 'dart:convert';

import 'package:anamanti_display/src/rust/api/engine.dart'
    show startSampleRecording, stopSampleRecording;
import 'package:anamanti_display/src/rust/api/wakeword.dart' as native;
import 'package:anamanti_display/src/settings/app_settings.dart';

/// The built-in wake word a household falls back to.
const String kBuiltInWakeWord = 'hey_jarvis';

/// A trained custom wake word installed on this display.
class CustomWakeWord {
  const CustomWakeWord({
    required this.modelName,
    required this.id,
    required this.phrase,
    required this.version,
    required this.threshold,
    required this.activeThreshold,
    this.quality = 'good',
  });

  /// From the model's metadata JSON (`installedCustomWakeWords` /
  /// `wakewordDownloadModel`).
  factory CustomWakeWord.fromMeta(Map<String, dynamic> m) => CustomWakeWord(
    modelName: m['model_name'] as String? ?? '',
    id: m['id'] as String? ?? '',
    phrase: m['phrase'] as String? ?? '',
    version: (m['version'] as num?)?.toInt() ?? 0,
    threshold: (m['threshold'] as num?)?.toDouble() ?? 0.5,
    activeThreshold: (m['active_threshold'] as num?)?.toDouble() ?? 0.7,
    quality: (m['metrics'] as Map?)?['quality'] as String? ?? 'good',
  );

  /// The model file stem the engine loads (`custom_<slug>_v<n>`).
  final String modelName;

  /// The Core's project id.
  final String id;
  final String phrase;
  final int version;
  final double threshold;
  final double activeThreshold;

  /// `good`, `ok` or `weak`, from the Core's evaluation.
  final String quality;
}

/// How a wake word is shown: a custom one by its phrase, a built-in one by name.
String wakeWordLabel(String modelName, List<CustomWakeWord> installed) {
  for (final w in installed) {
    if (w.modelName == modelName) return w.phrase;
  }
  final words = modelName.replaceAll('_', ' ').split(' ');
  return words
      .where((w) => w.isNotEmpty)
      .map((w) => w[0].toUpperCase() + w.substring(1))
      .join(' ');
}

/// Switch to `word` (null = the built-in wake word). A custom word brings the
/// thresholds the Core chose for it; leaving a custom word restores the defaults.
AppSettings applyWakeWord(AppSettings s, CustomWakeWord? word) {
  const defaults = AppSettings();
  if (word != null) {
    return s.copyWith(
      wakeWord: word.modelName,
      threshold: word.threshold,
      activeThreshold: word.activeThreshold,
    );
  }
  final wasCustom = s.wakeWord.startsWith('custom_');
  return s.copyWith(
    wakeWord: kBuiltInWakeWord,
    threshold: wasCustom ? defaults.threshold : s.threshold,
    activeThreshold: wasCustom ? defaults.activeThreshold : s.activeThreshold,
  );
}

/// The result of checking one recorded take.
class TakeResult {
  const TakeResult({required this.ok, required this.reason, this.path = ''});
  final bool ok;

  /// Empty when fine; else `no_speech`, `too_quiet`, `too_early`, `cut_off`,
  /// `clipped` or `too_long`.
  final String reason;
  final String path;
}

/// What the wizard needs from the Core and the recorder.
abstract class WakeWordClient {
  /// `{phrase, slug, syllables, ok, warnings[], near_misses[], read_aloud[]}`.
  Future<Map<String, dynamic>> checkPhrase(String phrase);
  Future<void> preview(String phrase);

  /// Returns the new project (`id`, `phrase`, `state`, `counts`, …).
  Future<Map<String, dynamic>> create(String phrase);

  /// Start recording to a file; returns its path.
  Future<String> startRecording(String stem);

  /// Stop recording; returns the path and whether the take sounds usable.
  Future<TakeResult> stopRecording({required bool checkTake});

  /// Upload a recording (then the local file is removed). `kind` is `positive`,
  /// `speech` or `background`. Returns the project.
  Future<Map<String, dynamic>> upload({
    required String projectId,
    required String kind,
    required String person,
    required int index,
    required String path,
  });
  Future<Map<String, dynamic>> deleteTake(
    String projectId,
    String person,
    int index,
  );
  Future<Map<String, dynamic>> train(String projectId);
  Future<Map<String, dynamic>> cancel(String projectId);
  Future<Map<String, dynamic>> project(String projectId);

  /// Every project on the Core.
  Future<List<Map<String, dynamic>>> projects();

  /// Download a model version and install it on this display.
  Future<CustomWakeWord> download(String id, int version);

  /// Make `id` the household's wake word (null = the built-in one).
  Future<void> activate(String? id);
  Future<void> delete(String projectId);

  /// Custom wake words installed on this display.
  Future<List<CustomWakeWord>> installed();

  /// While on, saying the wake word starts no conversation (the Test step).
  void setTestMode(bool on);
}

/// The real client: FRB calls into the Rust engine.
class FrbWakeWordClient implements WakeWordClient {
  FrbWakeWordClient({
    required this.orchestratorKey,
    required this.modelsDir,
    required this.samplesDir,
  });

  final String orchestratorKey;

  /// Where wake-word models live (`wakeWordModelDir()`).
  final String modelsDir;

  /// A scratch folder for takes awaiting upload.
  final String samplesDir;

  Future<Map<String, dynamic>> _call(
    String action, [
    Map<String, dynamic> fields = const {},
  ]) async {
    final text = await native.wakewordCall(
      orchestratorKey: orchestratorKey,
      discoveryTimeoutSecs: BigInt.zero,
      action: action,
      fieldsJson: jsonEncode(fields),
    );
    return jsonDecode(text) as Map<String, dynamic>;
  }

  @override
  Future<Map<String, dynamic>> checkPhrase(String phrase) =>
      _call('check_phrase', {'phrase': phrase});

  @override
  Future<void> preview(String phrase) => native.wakewordPreview(
    orchestratorKey: orchestratorKey,
    discoveryTimeoutSecs: BigInt.zero,
    phrase: phrase,
  );

  @override
  Future<Map<String, dynamic>> create(String phrase) =>
      _call('create', {'phrase': phrase});

  @override
  Future<String> startRecording(String stem) =>
      startSampleRecording(dir: samplesDir, fileStem: stem);

  @override
  Future<TakeResult> stopRecording({required bool checkTake}) async {
    final r = await stopSampleRecording();
    if (!checkTake) return TakeResult(ok: true, reason: '', path: r.path);
    final c = await native.checkWakeTake(path: r.path);
    return TakeResult(ok: c.ok, reason: c.reason, path: r.path);
  }

  @override
  Future<Map<String, dynamic>> upload({
    required String projectId,
    required String kind,
    required String person,
    required int index,
    required String path,
  }) async {
    final text = await native.wakewordUpload(
      orchestratorKey: orchestratorKey,
      discoveryTimeoutSecs: BigInt.zero,
      projectId: projectId,
      kind: kind,
      person: person,
      index: index,
      path: path,
    );
    return jsonDecode(text) as Map<String, dynamic>;
  }

  @override
  Future<Map<String, dynamic>> deleteTake(
    String projectId,
    String person,
    int index,
  ) => _call('delete_take', {
    'project_id': projectId,
    'person': person,
    'index': index,
  });

  @override
  Future<Map<String, dynamic>> train(String projectId) =>
      _call('train', {'project_id': projectId});

  @override
  Future<Map<String, dynamic>> cancel(String projectId) =>
      _call('cancel', {'project_id': projectId});

  @override
  Future<Map<String, dynamic>> project(String projectId) async {
    final r = await _call('status', {'project_id': projectId});
    return ((r['projects'] as List).first as Map).cast<String, dynamic>();
  }

  @override
  Future<List<Map<String, dynamic>>> projects() async {
    final r = await _call('status');
    return (r['projects'] as List)
        .map((p) => (p as Map).cast<String, dynamic>())
        .toList();
  }

  @override
  Future<CustomWakeWord> download(String id, int version) async {
    final text = await native.wakewordDownloadModel(
      orchestratorKey: orchestratorKey,
      discoveryTimeoutSecs: BigInt.zero,
      id: id,
      version: version,
      modelsDir: modelsDir,
    );
    return CustomWakeWord.fromMeta(jsonDecode(text) as Map<String, dynamic>);
  }

  @override
  Future<void> activate(String? id) => _call('activate', {'id': id});

  @override
  Future<void> delete(String projectId) =>
      _call('delete', {'project_id': projectId});

  @override
  Future<List<CustomWakeWord>> installed() async {
    final text = await native.installedCustomWakeWords(modelsDir: modelsDir);
    return (jsonDecode(text) as List)
        .map((m) => CustomWakeWord.fromMeta((m as Map).cast<String, dynamic>()))
        .toList();
  }

  @override
  void setTestMode(bool on) => native.setWakeTestMode(on_: on);
}
