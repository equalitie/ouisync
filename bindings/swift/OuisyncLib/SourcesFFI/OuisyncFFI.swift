import Foundation
@_exported import OuisyncLibCore
import OuisyncLibFFI

// ErrorCode from cbindgen is typedef uint16_t; Swift imports it as UInt16.
// The callback pointer type used by both start_service and stop_service.
private typealias ServiceCallback = @convention(c) (UnsafeRawPointer?, UInt16) -> Void

// MARK: - OuisyncService

public class OuisyncService {
    let handle: UnsafeMutableRawPointer

    private init(_ handle: UnsafeMutableRawPointer) {
        self.handle = handle
    }

    /// Initialize logging. Call before start().
    public static func initLog() {
        init_log()
    }

    /// Start the ouisync service and wait until it is ready to accept connections.
    /// Returns a service handle; call stop() when done.
    ///
    /// - Parameters:
    ///   - configDir: Path to the config directory of this service. Created if it doesn't exist.
    ///   - debugLabel: Optional label used to distinguish multiple services running in the same
    ///     process. Used mainly for testing and debugging the library itself.
    ///   - localEndpoint: Optional endpoint the service listens on for local client connections.
    ///     Either a unix domain socket (`"unix:///path/to/socket"`, relative paths are resolved
    ///     against the config dir) or a TCP endpoint with an auth key
    ///     (`"tcp://127.0.0.1:12345?auth_key=<64 hex digits>"`, port 0 picks a random free port).
    ///     If `nil`, the endpoint from `<configDir>/local_endpoint.conf` is used, or the platform
    ///     default if there is none. Either way the actual endpoint is written to
    ///     `local_endpoint.conf` so that clients can find it.
    public static func start(
        configDir: String,
        debugLabel: String? = nil,
        localEndpoint: String? = nil
    ) async throws -> OuisyncService {
        var rawHandle: UnsafeMutableRawPointer?

        do {
            try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
                let ctx = Unmanaged.passRetained(StartBox(cont)).toOpaque()
                rawHandle = configDir.withCString { cdir in
                    withOptionalCString(localEndpoint) { cendpoint in
                        withOptionalCString(debugLabel) { clabel in
                            start_service(cdir, cendpoint, clabel, serviceStarted, ctx)
                        }
                    }
                }
            }
        } catch {
            // start_service always returns a handle (the oneshot::Sender box).
            // Free it even when initialization fails; the callback won't fire.
            if let h = rawHandle {
                stop_service(h, serviceNoop, nil)
            }
            throw error
        }

        guard let h = rawHandle else {
            throw OuisyncLibCore.OuisyncError(.other, "start_service returned null")
        }
        return OuisyncService(h)
    }

    /// Stop the service and wait for shutdown to complete.
    public func stop() async throws {
        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
            let ctx = Unmanaged.passRetained(StopBox(cont)).toOpaque()
            stop_service(handle, serviceStopped, ctx)
        }
    }
}

private func withOptionalCString<R>(
    _ string: String?,
    _ body: (UnsafePointer<CChar>?) -> R
) -> R {
    if let string {
        return string.withCString { body($0) }
    } else {
        return body(nil)
    }
}

// MARK: - Continuation boxes

private class StartBox {
    let continuation: CheckedContinuation<Void, Error>
    init(_ c: CheckedContinuation<Void, Error>) { continuation = c }
}

private class StopBox {
    let continuation: CheckedContinuation<Void, Error>
    init(_ c: CheckedContinuation<Void, Error>) { continuation = c }
}

// MARK: - C callbacks (no captures — compatible with @convention(c))

private func serviceStarted(_ ctx: UnsafeRawPointer?, _ code: UInt16) {
    guard let ctx else { return }
    Unmanaged<StartBox>.fromOpaque(ctx).takeRetainedValue()
        .continuation.resume(with: serviceResult(code))
}

private func serviceStopped(_ ctx: UnsafeRawPointer?, _ code: UInt16) {
    guard let ctx else { return }
    Unmanaged<StopBox>.fromOpaque(ctx).takeRetainedValue()
        .continuation.resume(with: serviceResult(code))
}

private func serviceNoop(_: UnsafeRawPointer?, _: UInt16) {}

private func serviceResult(_ code: UInt16) -> Result<Void, Error> {
    if code == 0 {
        return .success(())
    }
    let errorCode = OuisyncLibCore.ErrorCode(rawValue: code) ?? .other
    return .failure(OuisyncLibCore.OuisyncError.dispatch(errorCode, "service error (code \(code))"))
}
