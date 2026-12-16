// Wire probe: capture ground-truth frames from a real Starsync server.
//
// Usage: dart tool/wire_probe.dart [wsBase]   (default ws://127.0.0.1:18081/sync)
//
// Prints one comment line per send phase, then every received frame
// verbatim (one JSON object per line). Runs two connections:
//   1. hello with the right secret, then ping / play / pause / report
//   2. hello with a wrong secret (expect err + close)
import 'dart:async';
import 'dart:convert';
import 'dart:io';

const _helloOk =
    '{"t":"hello","protoMin":17,"proto":17,"secret":"probe-pw",'
    '"user":{"name":"Probe","avatar":"","color":"#7e57c2"},"media":{},'
    '"client":"probeclient0000000001","seq":1,"app":"probe",'
    '"platform":"linux","caps":{"source":true,"resolve":true,"jellyfin":false}}';
const _helloBad =
    '{"t":"hello","protoMin":17,"proto":17,"secret":"nope",'
    '"user":{"name":"Probe2","avatar":"","color":"#7e57c2"},"media":{},'
    '"client":"probeclient0000000002","seq":1,"app":"probe",'
    '"platform":"linux","caps":{"source":true,"resolve":true,"jellyfin":false}}';

Future<void> main(List<String> args) async {
  final base = args.isNotEmpty ? args[0] : 'ws://127.0.0.1:18081/sync';
  final overall = Stopwatch()..start();

  // ---- Connection 1: good secret -------------------------------------------
  print('# === connection 1: $base (secret probe-pw) ===');
  final ws1 = await WebSocket.connect(base);
  var lastEventId = 0;
  final sub1 = ws1.listen((data) {
    final frame = '$data';
    print(frame);
    try {
      final decoded = jsonDecode(frame);
      if (decoded is Map && decoded['t'] == 'state') {
        final id = decoded['eventId'];
        if (id is int) lastEventId = id;
      }
      if (decoded is Map && decoded['t'] == 'welcome') {
        final st = decoded['state'];
        if (st is Map && st['eventId'] is int) lastEventId = st['eventId'] as int;
      }
    } catch (_) {
      // Not JSON; printed verbatim above anyway.
    }
  }, onDone: () {
    print('# connection 1 done, closeCode=${ws1.closeCode} closeReason=${ws1.closeReason}');
  }, onError: (Object e) {
    print('# connection 1 error: $e');
  });

  Future<void> send(String json, String label) async {
    print('# SEND $label: $json');
    ws1.add(json);
  }

  await send(_helloOk, 'hello');
  await Future<void>.delayed(const Duration(milliseconds: 2500));

  final pingC = DateTime.now().millisecondsSinceEpoch;
  await send('{"t":"ping","c":$pingC}', 'ping');
  await Future<void>.delayed(const Duration(milliseconds: 1200));

  await send('{"t":"play"}', 'play');
  await Future<void>.delayed(const Duration(milliseconds: 800));
  await send('{"t":"pause"}', 'pause');
  await Future<void>.delayed(const Duration(milliseconds: 1200));

  await send(
      '{"t":"report","position":0,"buffered":6,"eventId":$lastEventId}',
      'report (eventId=$lastEventId from last state)');
  await Future<void>.delayed(const Duration(milliseconds: 1200));

  print('# closing connection 1 (no bye)');
  await ws1.close();
  await sub1.cancel();
  print('# elapsed connection 1 opts: ${overall.elapsedMilliseconds}ms');

  // ---- Connection 2: wrong secret ------------------------------------------
  print('# === connection 2: $base (secret nope) ===');
  final ws2 = await WebSocket.connect(base);
  final done2 = Completer<void>();
  final sub2 = ws2.listen((data) {
    print('$data');
  }, onDone: () {
    print('# connection 2 done, closeCode=${ws2.closeCode} closeReason=${ws2.closeReason}');
    if (!done2.isCompleted) done2.complete();
  }, onError: (Object e) {
    print('# connection 2 error: $e');
    if (!done2.isCompleted) done2.complete();
  });
  print('# SEND hello (wrong secret): $_helloBad');
  ws2.add(_helloBad);
  await done2.future.timeout(const Duration(seconds: 3), onTimeout: () {
    print('# connection 2 timed out waiting for close; closeCode=${ws2.closeCode}');
  });
  try {
    await ws2.close();
  } catch (_) {
    // Already closed by the server.
  }
  await sub2.cancel();
  print('# total elapsed: ${overall.elapsedMilliseconds}ms');
  exit(0);
}
