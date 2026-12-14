import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:crypto/crypto.dart';
import 'package:hex/hex.dart';

import '../generated/api.g.dart'
    show
        InvalidData,
        MessageId,
        PermissionDenied,
        Request,
        Response,
        ResponseNone,
        RequestCancel,
        Unsupported,
        apiProtocolVersion;
import 'length_delimited_codec.dart';
import 'message_codec.dart';

/// Default time after which a request fails when the connection to the server can't be
/// established.
const defaultConnectTimeout = Duration(seconds: 30);

class Client {
  final _Connector _connector;

  _SocketState _state = const _Disconnected();

  // Completed when `close` is called. Stops connecting.
  final _closing = Completer<void>();

  var _nextMessageId = 0;
  final _responses = <int, Completer<Object?>>{};
  final _notifications = <int, StreamSink<Object?>>{};

  Client._(this._connector);

  /// Creates a client of the server with the given [configPath]. The connection is established
  /// lazily, on the first request.
  ///
  /// A request fails if the connection can't be established within [connectTimeout] (e.g. because
  /// the server isn't running). If it's `null`, the request waits until the connection is
  /// established. [minReconnectDelay] and [maxReconnectDelay] bound the delay between the connect
  /// attempts.
  ///
  /// Once established, the connection is not re-established when lost, because the server state
  /// tied to it (e.g. open repositories and files, subscriptions) is gone with it. Instead, all
  /// requests fail with [SocketException] and all subscriptions end with that error. To continue,
  /// create a new client.
  static Future<Client> connect({
    required String configPath,
    Duration minReconnectDelay = const Duration(milliseconds: 50),
    Duration maxReconnectDelay = const Duration(seconds: 1),
    Duration? connectTimeout = defaultConnectTimeout,
  }) async {
    final connector = _Connector(
      configDir: configPath,
      minDelay: minReconnectDelay,
      maxDelay: maxReconnectDelay,
      timeout: connectTimeout,
    );

    return Client._(connector);
  }

  /// Number of requests waiting for a response. Intended for tests.
  int get pendingRequestCount => _responses.length;

  Future<Response> invoke(Request request) async {
    final id = _nextMessageId++;
    return await _invokeWithMessageId(id, request);
  }

  Stream<Response> subscribe<T>(Request request) {
    final controller = StreamController<Response>();
    final id = _nextMessageId++;

    controller.onListen = () =>
        unawaited(_onSubscriptionListen(id, request, controller.sink));

    controller.onCancel = () => unawaited(_onSubscriptionCancel(id));

    return controller.stream.cast();
  }

  Future<void> close() async {
    if (!_closing.isCompleted) {
      _closing.complete();
    }

    while (true) {
      final state = _state;

      switch (state) {
        case _Transitioning():
          await state.future;
        case _Disconnected():
        case _Lost():
          _state = _Closed();
          return;
        case _Connected():
          final completer = Completer();
          _state = _Transitioning(completer.future);

          await state.subscription.cancel();
          await state.socket.close();

          _state = _Closed();
          completer.complete();
          return;
        case _Closed():
          return;
      }
    }
  }

  Future<Response> _invokeWithMessageId(int id, Request request) async {
    final bytes = encodeLengthDelimited(encodeMessage(id, request));
    final socket = await _ensureConnected();

    // Register the response only once connected, so it isn't left behind when connecting fails.
    // No response can arrive before the request is sent below.
    final completer = Completer();
    final response = completer.future;
    _responses[id] = completer;

    try {
      socket.add(bytes);
    } catch (e, st) {
      // Throws only if the socket has been closed already, e.g. because the connection was lost
      // while we were waiting for it. Fails also the response registered above.
      _lose(e is SocketException ? e : _connectionLost(), st);
    }

    return await response;
  }

  Future<Socket> _ensureConnected() async {
    while (true) {
      final state = _state;

      switch (state) {
        case _Transitioning():
          await state.future;
        case _Disconnected():
          final completer = Completer();
          _state = _Transitioning(completer.future);

          final Socket socket;
          final Stream<Uint8List> stream;

          try {
            (socket, stream) = await _connector.connect(_closing.future);
          } catch (_) {
            // Let the next request try again.
            _state = _Disconnected();
            completer.complete();
            rethrow;
          }

          final subscription = stream.transform(LengthDelimitedCodec()).listen(
                _receive,
                onError: _receiveError,
                onDone: _receiveDone,
              );

          _state = _Connected(socket, subscription);
          completer.complete();
        case _Connected():
          return state.socket;
        case _Lost():
          throw _connectionLost();
        case _Closed():
          throw StateError('client closed');
      }
    }
  }

  void _receive(Uint8List bytes) {
    final message = decodeMessage(bytes);

    switch (message) {
      case MessageSuccess():
        final completer = _responses.remove(message.id);
        if (completer != null) {
          completer.complete(message.payload);
          return;
        }

        if (message.payload is ResponseNone) {
          // Stream closed by the service.
          final sink = _notifications.remove(message.id);
          if (sink != null) {
            sink.close();
          }
        } else {
          final sink = _notifications[message.id];
          if (sink != null) {
            sink.add(message.payload);
          }
        }

      case MessageFailure():
        final completer = _responses.remove(message.id);
        if (completer != null) {
          completer.completeError(message.exception);
          return;
        }

        final sink = _notifications[message.id];
        if (sink != null) {
          sink.addError(message.exception);
        }

      case MalformedPayload():
        final completer = _responses.remove(message.id);
        final exception = InvalidData('invalid response');

        if (completer != null) {
          completer.completeError(exception);
          return;
        }

        final sink = _notifications[message.id];
        if (sink != null) {
          sink.addError(exception);
        }

      case MalformedMessage():
    }
  }

  void _receiveError(Object error, StackTrace st) => _lose(error, st);

  void _receiveDone() => _lose(_connectionLost());

  // The connection has been lost: fail all pending requests and subscriptions and don't accept any
  // new ones.
  void _lose(Object error, [StackTrace? st]) {
    final state = _state;
    if (state is _Connected) {
      _state = _Lost();
      // Already disconnected, so just release the resources.
      unawaited(state.subscription.cancel());
      state.socket.destroy();
    }

    for (final completer in _responses.takeValues()) {
      completer.completeError(error, st);
    }

    for (final sink in _notifications.takeValues()) {
      sink.addError(error, st);
      unawaited(sink.close());
    }
  }

  Future<void> _onSubscriptionListen(
    int id,
    Request request,
    StreamSink<Object?> sink,
  ) async {
    _notifications[id] = sink;

    try {
      await _invokeWithMessageId(id, request);
    } catch (e, st) {
      _notifications.remove(id);
      sink.addError(e, st);
    }
  }

  Future<void> _onSubscriptionCancel(int id) async {
    _notifications.remove(id);

    while (true) {
      final state = _state;
      switch (state) {
        case _Transitioning():
          await state.future;
        case _Connected():
          await invoke(RequestCancel(id: MessageId(id)));
          return;
        case _Closed():
        case _Disconnected():
        case _Lost():
          return;
      }
    }
  }
}

_minDuration(Duration a, Duration b) => (a < b) ? a : b;

SocketException _connectionLost() =>
    const SocketException('connection to the server lost');

final class _ServiceEndpoint {
  final InternetAddress address;
  final int port;
  final List<int>? authKey;

  _ServiceEndpoint(this.address, [this.port = 0, this.authKey]);
}

Future<_ServiceEndpoint> _readServiceEndpoint(String dir) async {
  // The config file takes precedence over the unix socket in the config dir, because the socket
  // might be a stale leftover from a previous service run while the current service is listening
  // somewhere else. The socket is used only by older services which don't write the config file
  // when listening on it.
  final conf = File('$dir/local_endpoint.conf');
  if (!await conf.exists()) {
    final unixSocket = File('$dir/local_endpoint.sock');
    if (await unixSocket.exists()) {
      return _ServiceEndpoint(
        InternetAddress(unixSocket.path, type: InternetAddressType.unix),
      );
    }
  }

  final content = await conf.readAsString();

  final raw = json.decode(content);
  if (raw is! String) {
    throw FormatException('invalid service endpoint: $raw');
  }

  const unixScheme = 'unix://';

  if (raw.startsWith(unixScheme)) {
    // Relative path is resolved against the config dir.
    var path = raw.substring(unixScheme.length);
    if (!File(path).isAbsolute) {
      path = '$dir/$path';
    }

    return _ServiceEndpoint(
      InternetAddress(path, type: InternetAddressType.unix),
    );
  }

  final uri = Uri.tryParse(raw);

  if (uri == null) {
    throw FormatException('invalid service endpoint: $raw');
  }

  if (uri.scheme != 'tcp') {
    throw FormatException(
      'invalid service endpoint: $raw - unsupported scheme',
    );
  }

  if (!uri.queryParameters.containsKey('auth_key')) {
    throw FormatException(
      'invalid service endpoint: $raw - missing auth_key query parameter',
    );
  }

  // NOTE: `Uri` treats 0 as the default port for unknown schemes, so `uri.port` is 0 both when the
  // port is missing and when it's explicitly 0. Either way it's useless to the client.
  final port = uri.port;
  if (port == 0) {
    throw FormatException(
      'invalid service endpoint: $raw - missing or zero port',
    );
  }

  final addr = uri.host;
  final authKey = HEX.decode(uri.queryParameters['auth_key']!);

  return _ServiceEndpoint(InternetAddress(addr), port, authKey);
}

class _Connector {
  final String configDir;
  final Duration minDelay;
  final Duration maxDelay;
  final Duration? timeout;

  const _Connector({
    required this.configDir,
    this.minDelay = const Duration(milliseconds: 50),
    this.maxDelay = const Duration(seconds: 1),
    this.timeout,
  });

  /// Connects to the server, retrying until it succeeds, the timeout expires or [cancel]
  /// completes (in which case it throws `StateError`).
  Future<(Socket, Stream<Uint8List>)> connect(Future<void> cancel) async {
    final stopwatch = Stopwatch()..start();
    var delay = minDelay;
    var cancelled = false;

    unawaited(cancel.then((_) => cancelled = true));

    while (true) {
      if (cancelled) {
        throw StateError('client closed');
      }

      try {
        // Read the endpoint on every attempt, because the server might be listening on a different
        // one than before (e.g. it had to rebind its listener). If the file doesn't exist yet or
        // is just being rewritten, the attempt fails and is retried.
        final endpoint = await _readServiceEndpoint(configDir);

        final socket = await Socket.connect(endpoint.address, endpoint.port);

        try {
          final stream = socket.asBroadcastStream();
          final reader = _Reader(stream);

          await _negotiateProtocolVersion(reader, socket);
          await _authenticate(reader, socket, endpoint.authKey);

          return (socket, stream);
        } catch (_) {
          socket.destroy();
          rethrow;
        }
      } on SocketException {
        if (_timedOut(stopwatch)) rethrow;
      } on FileSystemException {
        // The endpoint file doesn't exist yet or can't be read.
        if (_timedOut(stopwatch)) rethrow;
      } on FormatException {
        // Invalid content of the endpoint file.
        if (_timedOut(stopwatch)) rethrow;
      }

      delay = _minDuration(delay * 2, maxDelay);
      await Future.any([Future<void>.delayed(delay), cancel]);
    }
  }

  bool _timedOut(Stopwatch stopwatch) {
    final timeout = this.timeout;
    return timeout != null && stopwatch.elapsed >= timeout;
  }

  // Negotiate the API protocol version with the service. See
  // `service/src/transport/local/protocol_negotiation.rs` for the description of the protocol.
  Future<int> _negotiateProtocolVersion(_Reader reader, IOSink sink) async {
    final clientVersion = apiProtocolVersion;

    sink.add(
      (ByteData(
        8,
      )..setUint64(0, clientVersion, Endian.big)).buffer.asUint8List(),
    );

    final serverVersion = ByteData.sublistView(
      Uint8List.fromList(await reader.read(8)),
    ).getUint64(0, Endian.big);

    if (serverVersion != clientVersion) {
      throw Unsupported(
        'unsupported protocol version (client: $clientVersion, server: $serverVersion)',
      );
    }

    return serverVersion;
  }

  Future<void> _authenticate(
    _Reader reader,
    IOSink sink,
    List<int>? authKey,
  ) async {
    if (authKey == null) {
      return;
    }

    const challengeSize = 256;
    const proofSize = 32;

    final random = Random.secure();
    final hmac = Hmac(sha256, authKey);

    final clientChallenge = List<int>.generate(
      challengeSize,
      (_) => random.nextInt(256),
    );

    sink.add(clientChallenge);

    final serverProof = Digest(await reader.read(proofSize));
    if (serverProof != hmac.convert(clientChallenge)) {
      throw PermissionDenied('server authentication failed');
    }

    final serverChallenge = await reader.read(challengeSize);
    final clientProof = hmac.convert(serverChallenge);

    sink.add(clientProof.bytes);
  }
}

sealed class _SocketState {
  const _SocketState();
}

class _Transitioning extends _SocketState {
  final Future<void> future;

  const _Transitioning(this.future);
}

class _Disconnected extends _SocketState {
  const _Disconnected();
}

class _Connected extends _SocketState {
  final Socket socket;
  final StreamSubscription<Uint8List> subscription;

  const _Connected(this.socket, this.subscription);
}

// The connection was established but then lost. Terminal, like `_Closed`.
class _Lost extends _SocketState {
  const _Lost();
}

class _Closed extends _SocketState {
  const _Closed();
}

class _Reader {
  final Stream<Uint8List> stream;
  final builder = BytesBuilder();

  _Reader(this.stream);

  Future<List<int>> read(int length) async {
    if (builder.length < length) {
      await for (final chunk in stream) {
        builder.add(chunk);

        if (builder.length >= length) {
          break;
        }
      }
    }

    // The connection has been closed (e.g. the server is being stopped).
    if (builder.length < length) {
      throw SocketException.closed();
    }

    final bytes = builder.takeBytes();
    final output = bytes.sublist(0, length);
    builder.add(bytes.sublist(length));

    return output;
  }
}

extension<K, V> on Map<K, V> {
  List<V> takeValues() {
    final values = this.values.toList();
    clear();
    return values;
  }
}
