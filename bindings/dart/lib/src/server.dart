import 'dart:io';

import 'server/ffi.dart';
import 'server/method_channel.dart';

/// Handle to a Ouisync service.
abstract class Server {
  final String configPath;
  final String? debugLabel;
  final String? localEndpoint;

  Server({required this.configPath, this.debugLabel, this.localEndpoint});

  /// Creates the server.
  ///
  /// [configPath] is the path to the config directory of the service. It's created if it doesn't
  /// exist.
  ///
  /// [debugLabel] is an optional label used to distinguish multiple services running in the same
  /// process. Used mainly for testing and debugging the library itself.
  ///
  /// [localEndpoint] is an optional endpoint the service listens on for local client connections.
  /// Either a unix domain socket (`"unix:///path/to/socket"`, relative paths are resolved against
  /// the config dir) or a TCP endpoint with an auth key
  /// (`"tcp://127.0.0.1:12345?auth_key=<64 hex digits>"`, port 0 picks a random free port). If
  /// `null`, the endpoint from `<configPath>/local_endpoint.conf` is used, or the platform default
  /// if there is none. Either way the actual endpoint is written to `local_endpoint.conf` so that
  /// clients can find it.
  ///
  /// Note: [debugLabel] and [localEndpoint] are currently ignored on Android.
  factory Server.create({
    required String configPath,
    String? debugLabel,
    String? localEndpoint,
  }) {
    if (Platform.isAndroid) {
      return MethodChannelServer(
        configPath: configPath,
        debugLabel: debugLabel,
        localEndpoint: localEndpoint,
      );
    } else {
      return FfiServer(
        configPath: configPath,
        debugLabel: debugLabel,
        localEndpoint: localEndpoint,
      );
    }
  }

  /// Initializes logging in the underlying Ouisync service.
  Future<void> initLog();

  /// Starts the server. After this function completes the server is ready to accept client
  /// connections.
  Future<void> start();

  /// Stops the server.
  Future<void> stop();

  /// Setup notification indicating the server is running. Currently this has effect only on
  /// Android (where the server is backed by [foreground service]
  /// (https://developer.android.com/develop/background-work/services/fgs)).
  Future<void> notify({
    String? channelName,
    String? contentTitle,
    String? contentText,
  }) =>
      Future.value();
}
