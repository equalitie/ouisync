import 'dart:async';
import 'dart:convert' show json;
import 'dart:io' as io;
import 'dart:math' show Random;
import 'dart:typed_data';

import 'package:ouisync/ouisync.dart';
import 'package:ouisync/src/client.dart';
import 'package:test/test.dart';

void main() {
  late io.Directory temp;

  setUp(() async {
    temp = await io.Directory.systemTemp.createTemp();
  });

  tearDown(() async {
    await temp.delete(recursive: true);
  });

  // Run sanity check with the default API protocol transport (unix domain socket on platforms that
  // support it, TCP on loopback otherwise)
  test('sanity check default', () => _sanityCheck('${temp.path}/config'));

  // Run sanity check with TCP on loopback as the API protocol transport.
  test('sanity check tcp', () async {
    final configPath = '${temp.path}/config';

    final conf = io.File('$configPath/local_endpoint.conf');
    await conf.create(recursive: true);
    await conf.writeAsString(
      json.encode(
        Uri(
          scheme: 'tcp',
          host: '127.0.0.1',
          port: 0,
          queryParameters: {'auth_key': _randomHex(64)},
        ).toString(),
      ),
    );

    await _sanityCheck(configPath);
  });

  // Run sanity check with unix domain socket at custom location as the API protocol transport.
  test(
    'sanity check unix custom path',
    () async {
      final configPath = '${temp.path}/config';
      final socketDir = await io.Directory('${temp.path}/sockets').create();

      final conf = io.File('$configPath/local_endpoint.conf');
      await conf.create(recursive: true);
      await conf.writeAsString(
        json.encode('unix://${socketDir.path}/ouisync.sock'),
      );

      await _sanityCheck(configPath);

      expect(
        await io.File('$configPath/local_endpoint.sock').exists(),
        isFalse,
      );
    },
    skip: io.Platform.isWindows
        ? 'unix domain sockets not supported on windows'
        : false,
  );

  // Run sanity check with TCP on loopback passed explicitly to `Server.create`.
  test(
    'sanity check tcp explicit',
    () => _sanityCheck(
      '${temp.path}/config',
      localEndpoint: 'tcp://127.0.0.1:0?auth_key=${_randomHex(64)}',
    ),
  );

  // Run sanity check with unix domain socket at custom location passed explicitly to
  // `Server.create`.
  test(
    'sanity check unix explicit',
    () async {
      final configPath = '${temp.path}/config';
      final socketDir = await io.Directory('${temp.path}/sockets').create();

      await _sanityCheck(
        configPath,
        localEndpoint: 'unix://${socketDir.path}/ouisync.sock',
      );

      expect(
        await io.File('$configPath/local_endpoint.sock').exists(),
        isFalse,
      );
    },
    skip: io.Platform.isWindows
        ? 'unix domain sockets not supported on windows'
        : false,
  );

  // A leftover socket file in the config dir doesn't shadow the endpoint in
  // `local_endpoint.conf`.
  test('stale unix socket ignored', () async {
    final configPath = '${temp.path}/config';
    await io.File('$configPath/local_endpoint.sock').create(recursive: true);

    await _sanityCheck(
      configPath,
      localEndpoint: 'tcp://127.0.0.1:0?auth_key=${_randomHex(64)}',
    );
  });

  // Explicitly passed endpoint takes precedence over the one in `local_endpoint.conf`.
  test('explicit endpoint overrides config', () async {
    final configPath = '${temp.path}/config';

    // Endpoint in the config file is invalid so the service would fail to start if it used it.
    final conf = io.File('$configPath/local_endpoint.conf');
    await conf.create(recursive: true);
    await conf.writeAsString(json.encode('bogus://'));

    await _sanityCheck(
      configPath,
      localEndpoint: 'tcp://127.0.0.1:0?auth_key=${_randomHex(64)}',
    );
  });

  // Starting the service with malformed endpoint must fail.
  for (final endpoint in [
    '',
    '127.0.0.1:0',
    'bogus://',
    'tcp://127.0.0.1:0',
    'tcp://127.0.0.1:0?auth_key=xyz',
  ]) {
    test('start invalid endpoint ($endpoint)', () async {
      final server = Server.create(
        configPath: '${temp.path}/config',
        localEndpoint: endpoint,
      );

      await expectLater(server.start(), throwsA(isA<InvalidInput>()));
    });
  }

  // Connecting to TCP service address with missing or zero port must fail. The endpoint is read on
  // every connection attempt and an invalid one is retried (the service might not have written the
  // actual port yet), so the error surfaces once the connect timeout expires.
  for (final endpoint in ['127.0.0.1', '127.0.0.1:0', '[::1]', '[::1]:0']) {
    test('connect tcp invalid port ($endpoint)', () async {
      final configPath = '${temp.path}/config';

      final conf = io.File('$configPath/local_endpoint.conf');
      await conf.create(recursive: true);
      await conf.writeAsString(
        json.encode('tcp://$endpoint?auth_key=${_randomHex(64)}'),
      );

      final client = await Client.connect(
        configPath: configPath,
        connectTimeout: const Duration(milliseconds: 500),
      );

      try {
        await expectLater(
          client.invoke(RequestSessionGetStoreDirs()),
          throwsA(isA<FormatException>()),
        );
      } finally {
        await client.close();
      }
    });
  }

  // Connecting to a service that uses a different API protocol version must fail.
  test('connect unsupported protocol version', () async {
    final configPath = '${temp.path}/config';

    // Fake service which responds with an unsupported protocol version.
    final server = await io.ServerSocket.bind(
      io.InternetAddress.loopbackIPv4,
      0,
    );
    final clientVersions = <int>[];

    server.listen((socket) {
      final bytes = BytesBuilder();

      socket.listen((chunk) {
        bytes.add(chunk);

        if (bytes.length < 8) {
          return;
        }

        clientVersions.add(
          ByteData.sublistView(bytes.takeBytes()).getUint64(0, Endian.big),
        );

        socket.add(
          (ByteData(8)..setUint64(0, apiProtocolVersion + 1, Endian.big)).buffer
              .asUint8List(),
        );
        unawaited(socket.close());
      });
    });

    final conf = io.File('$configPath/local_endpoint.conf');
    await conf.create(recursive: true);
    await conf.writeAsString(
      json.encode(
        Uri(
          scheme: 'tcp',
          host: '127.0.0.1',
          port: server.port,
          queryParameters: {'auth_key': _randomHex(64)},
        ).toString(),
      ),
    );

    final client = await Client.connect(configPath: configPath);

    try {
      // Repeat to check the client recovers from the failed connection attempt instead of getting
      // stuck.
      for (var i = 0; i < 2; ++i) {
        await expectLater(
          client.invoke(RequestSessionGetStoreDirs()),
          throwsA(isA<Unsupported>()),
        );
      }

      expect(clientVersions, equals([apiProtocolVersion, apiProtocolVersion]));
    } finally {
      await client.close();
      await server.close();
    }
  });

  test('server already running', () async {
    final configPath = '${temp.path}/config';

    final server0 = Server.create(configPath: configPath);
    final server1 = Server.create(configPath: configPath);

    await server0.start();
    await expectLater(server1.start(), throwsA(isA<ServiceAlreadyRunning>()));

    final client = await Client.connect(configPath: configPath);

    try {
      expect(
        await client.invoke(RequestSessionGetStoreDirs()),
        isA<ResponsePaths>(),
      );
    } finally {
      await client.close();
      await server0.stop();
    }
  });

  // When the server is restarted on a different port, the client reconnects to the new port (read
  // from the endpoint file).
  test('reconnect to a different port', () async {
    final configPath = '${temp.path}/config';
    final authKey = _randomHex(64);

    await _writeTcpEndpoint(configPath, port: 0, authKey: authKey);

    final server = Server.create(configPath: configPath);
    await server.start();

    final client = await Client.connect(configPath: configPath);

    try {
      expect(
        await client.invoke(RequestSessionGetStoreDirs()),
        isA<ResponsePaths>(),
      );

      await server.stop();

      // Make the restarted server bind to a random (different) port. It then writes the new port
      // to the endpoint file.
      final oldPort = (await _readTcpEndpoint(configPath)).port;
      await _writeTcpEndpoint(configPath, port: 0, authKey: authKey);

      await server.start();

      final newPort = (await _readTcpEndpoint(configPath)).port;
      expect(newPort, isNot(oldPort));

      expect(
        await client
            .invoke(RequestSessionGetStoreDirs())
            .timeout(const Duration(seconds: 10)),
        isA<ResponsePaths>(),
      );
    } finally {
      // `close` hangs while the client is still trying to reconnect, so don't wait for it forever
      // (to report the actual failure instead of the test timing out).
      await client.close().timeout(
        const Duration(seconds: 5),
        onTimeout: () {},
      );
      await server.stop();
    }
  });

  // Without a running server, a request fails after the connect timeout. The client stays usable,
  // so a later request succeeds once the server is running.
  test('connect timeout', () async {
    final configPath = '${temp.path}/config';
    final client = await Client.connect(
      configPath: configPath,
      connectTimeout: const Duration(milliseconds: 500),
    );

    await expectLater(
      client.invoke(RequestSessionGetStoreDirs()),
      throwsA(isA<io.FileSystemException>()),
    );

    // The failed request isn't left behind.
    expect(client.pendingRequestCount, 0);

    final server = Server.create(configPath: configPath);
    await server.start();

    try {
      expect(
        await client.invoke(RequestSessionGetStoreDirs()),
        isA<ResponsePaths>(),
      );
    } finally {
      await client.close();
      await server.stop();
    }
  });

  // Closing the client while it's trying to connect doesn't wait for the connection attempts to
  // succeed or time out, and the pending request fails.
  test('close while connecting', () async {
    final configPath = '${temp.path}/config';
    final client = await Client.connect(
      configPath: configPath,
      connectTimeout: null,
    );

    // No server is running, so this keeps trying to connect.
    final request = expectLater(
      client.invoke(RequestSessionGetStoreDirs()),
      throwsA(isA<StateError>()),
    );
    await Future<void>.delayed(const Duration(milliseconds: 200));

    await client.close().timeout(const Duration(seconds: 5));
    await request;
  });

  // A connection closed by the server during authentication (e.g. because the server is being
  // stopped) is a connection error, so it's retried like any other.
  test('connection closed during authentication', () async {
    final configPath = '${temp.path}/config';

    // Fake server which negotiates the protocol version, reads the client's challenge and then
    // closes the connection. Reading it first makes the close clean, so the client sees the end of
    // the stream (not a reset).
    final server =
        await io.ServerSocket.bind(io.InternetAddress.loopbackIPv4, 0);
    server.listen((socket) {
      var received = 0;
      var negotiated = false;

      socket.listen((data) {
        received += data.length;

        if (!negotiated && received >= 8) {
          negotiated = true;
          socket.add(
            (ByteData(8)..setUint64(0, apiProtocolVersion, Endian.big)).buffer
                .asUint8List(),
          );
        }

        if (received >= 8 + 256) {
          unawaited(socket.close());
        }
      });
    });

    await _writeTcpEndpoint(configPath, port: server.port, authKey: '00' * 32);

    final client = await Client.connect(
      configPath: configPath,
      connectTimeout: const Duration(seconds: 1),
    );

    try {
      await expectLater(
        client.invoke(RequestSessionGetStoreDirs()),
        throwsA(isA<io.SocketException>()),
      );
    } finally {
      await client.close();
      await server.close();
    }
  });
}

Future<void> _sanityCheck(String configPath, {String? localEndpoint}) async {
  final server = Server.create(
    configPath: configPath,
    localEndpoint: localEndpoint,
  );
  await server.start();
  final client = await Client.connect(configPath: configPath);

  expect(
    await client.invoke(RequestSessionGetStoreDirs()),
    isA<ResponsePaths>(),
  );

  await client.close();
  await server.stop();
}

String _randomHex(int length) {
  const alphabet = '0123456789abcdef';
  final rng = Random();
  return List.generate(
    length,
    (_) => alphabet[rng.nextInt(alphabet.length)],
  ).join();
}

Future<void> _writeTcpEndpoint(
  String configPath, {
  required int port,
  required String authKey,
}) async {
  final conf = io.File('$configPath/local_endpoint.conf');
  await conf.create(recursive: true);
  await conf.writeAsString(
    json.encode(
      Uri(
        scheme: 'tcp',
        host: '127.0.0.1',
        port: port,
        queryParameters: {'auth_key': authKey},
      ).toString(),
    ),
  );
}

Future<Uri> _readTcpEndpoint(String configPath) async {
  final conf = io.File('$configPath/local_endpoint.conf');
  return Uri.parse(json.decode(await conf.readAsString()) as String);
}
