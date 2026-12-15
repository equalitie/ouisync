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

class Client {
  late _SocketState _state;

  var _nextMessageId = 0;
  final _responses = <int, Completer<Object?>>{};
  final _notifications = <int, StreamSink<Object?>>{};

  Client._(Socket socket, Stream<Uint8List> stream) {
    final subscription = stream.transform(LengthDelimitedCodec()).listen(
          _receive,
          onError: _receiveError,
          onDone: _receiveDone,
        );

    _state = _Connected(socket, subscription);
  }

  /// Connects to the server with the given [configPath]. Makes a single attempt and throws if it
  /// fails (e.g. [FileSystemException] or [SocketException] if the server isn't running).
  /// Waiting for the server is up to the caller.
  ///
  /// The connection is not re-established when lost, because the server state tied to it (e.g.
  /// open repositories and files, subscriptions) is gone with it. Instead, all requests fail with
  /// [ConnectionLost] and all subscriptions end with that error. To continue, create a new client.
  static Future<Client> connect({required String configPath}) async {
    final (socket, stream) = await _Connector(configPath).connect();
    return Client._(socket, stream);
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

  /// Closes the connection. Subscriptions end. Requests waiting for a response never complete
  /// (failing them would surface as errors in code which issued them without waiting for the
  /// result).
  Future<void> close() async {
    final state = _state;
    _state = const _Closed();

    // Just drop them, so they don't keep the code waiting for them alive.
    _responses.clear();

    for (final sink in _notifications.takeValues()) {
      unawaited(sink.close());
    }

    if (state is _Connected) {
      await state.subscription.cancel();
      await state.socket.close();
    }
  }

  Future<Response> _invokeWithMessageId(int id, Request request) async {
    final bytes = encodeLengthDelimited(encodeMessage(id, request));

    final socket = switch (_state) {
      _Connected(socket: final socket) => socket,
      _Lost() => throw ConnectionLost(),
      _Closed() => throw StateError('client closed'),
    };

    // No response can arrive before the request is sent below.
    final completer = Completer();
    final response = completer.future;
    _responses[id] = completer;

    try {
      socket.add(bytes);
    } catch (e, st) {
      // Throws only if the socket has been closed already, e.g. because the connection was lost
      // while we were waiting for it. Fails also the response registered above.
      _lose(ConnectionLost(e), st);
    }

    return await response;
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

  void _receiveError(Object error, StackTrace st) =>
      _lose(ConnectionLost(error), st);

  void _receiveDone() => _lose(ConnectionLost());

  // The connection has been lost: fail all pending requests and subscriptions and don't accept any
  // new ones.
  void _lose(ConnectionLost error, [StackTrace? st]) {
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
      // If the subscription is no longer registered, its sink has already been closed (by `close`
      // or `_lose`), so there's nothing to report the error to.
      if (_notifications.remove(id) != null) {
        sink.addError(e, st);
      }
    }
  }

  Future<void> _onSubscriptionCancel(int id) async {
    _notifications.remove(id);

    if (_state is _Connected) {
      await invoke(RequestCancel(id: MessageId(id)));
    }
  }
}

/// Thrown by requests, and emitted by subscriptions, once the connection to the server has been
/// lost (see [Client.connect]).
class ConnectionLost extends SocketException {
  /// The error that caused the connection to be lost, if any (`null` e.g. when the server closed
  /// the connection).
  final Object? cause;

  ConnectionLost([this.cause])
      : super(
          'connection to the server lost',
          osError: cause is SocketException ? cause.osError : null,
        );

  @override
  String toString() =>
      cause != null ? '${super.toString()}: $cause' : super.toString();
}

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

  const _Connector(this.configDir);

  /// Connects to the server and performs the handshake. Single attempt.
  Future<(Socket, Stream<Uint8List>)> connect() async {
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
    final serverChallenge = await reader.read(challengeSize);

    // Each proof covers its role and both challenges (see `service/src/transport/local/auth.rs`).
    Digest proof(String label) => hmac.convert([
          ...label.codeUnits,
          ...clientChallenge,
          ...serverChallenge,
        ]);

    if (serverProof != proof('ouisync-server')) {
      throw PermissionDenied('server authentication failed');
    }

    sink.add(proof('ouisync-client').bytes);
  }
}

sealed class _SocketState {
  const _SocketState();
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
