import Foundation
import Testing
import Network
import OuisyncLib

// Each @Test calls withFixture, which handles service + session lifecycle.
// This avoids relying on async deinit (not supported in Swift Testing).
// configDir is passed to the body so tests can open additional sessions.
private func withFixture(
    _ body: (_ session: Session, _ configDir: String) async throws -> Void
) async throws {
    let tempDir = FileManager.default.temporaryDirectory
        .appendingPathComponent("ouisync-\(UUID().uuidString)")
    let configDir = tempDir.appendingPathComponent("config").path
    let storeDir = tempDir.appendingPathComponent("store").path
    try FileManager.default.createDirectory(atPath: storeDir, withIntermediateDirectories: true)

    OuisyncService.initLog()
    let service = try await OuisyncService.start(configDir: configDir)
    let session = try await Session.create(configPath: configDir)
    try await session.setStoreDirs([storeDir])

    var bodyError: Error?
    do {
        try await body(session, configDir)
    } catch {
        bodyError = error
    }

    await session.close()
    try? await service.stop()
    try? FileManager.default.removeItem(at: tempDir)

    if let error = bodyError { throw error }
}

@Suite struct OuisyncLibTests {

    // MARK: - Repository

    @Test func listRepositoriesEmpty() async throws {
        try await withFixture { session, _ in
            let repos = try await session.listRepositories()
            #expect(repos.isEmpty)
        }
    }

    @Test func createRepository() async throws {
        try await withFixture { session, _ in
            let repo = try await session.createRepository("repo")
            defer { Task { try? await repo.close() } }

            let repos = try await session.listRepositories()
            #expect(repos.count == 1)
        }
    }

    @Test func deleteRepository() async throws {
        try await withFixture { session, _ in
            let repo = try await session.createRepository("repo")
            try await repo.delete()

            let repos = try await session.listRepositories()
            #expect(repos.isEmpty)
        }
    }

    @Test func multipleRepositories() async throws {
        try await withFixture { session, _ in
            let a = try await session.createRepository("a")
            defer { Task { try? await a.close() } }
            let b = try await session.createRepository("b")
            defer { Task { try? await b.close() } }

            let repos = try await session.listRepositories()
            #expect(repos.count == 2)
        }
    }

    // MARK: - File

    @Test func fileWriteAndRead() async throws {
        try await withFixture { session, _ in
            let content = Data("hello ouisync".utf8)
            let repo = try await session.createRepository("repo")
            defer { Task { try? await repo.close() } }

            let fileW = try await repo.createFile("test.txt")
            try await fileW.write(0, content)
            try await fileW.flush()
            try await fileW.close()

            let fileR = try await repo.openFile("test.txt")
            defer { Task { try? await fileR.close() } }
            let length = try await fileR.getLength()
            let data = try await fileR.read(0, length)
            #expect(data == content)
        }
    }

    @Test func fileTruncate() async throws {
        try await withFixture { session, _ in
            let repo = try await session.createRepository("repo")
            defer { Task { try? await repo.close() } }

            let file = try await repo.createFile("test.txt")
            defer { Task { try? await file.close() } }

            try await file.write(0, Data("hello world".utf8))
            try await file.flush()
            #expect(try await file.getLength() == 11)

            try await file.truncate(5)
            #expect(try await file.getLength() == 5)

            let slice = try await file.read(0, 5)
            #expect(String(data: slice, encoding: .utf8) == "hello")
        }
    }

    @Test func openMissingFileThrows() async throws {
        try await withFixture { session, _ in
            let repo = try await session.createRepository("repo")
            defer { Task { try? await repo.close() } }

            await #expect(throws: OuisyncError.NotFound.self) {
                _ = try await repo.openFile("missing.txt")
            }
        }
    }

    // MARK: - Session

    @Test func multipleSessionsSameRuntimeId() async throws {
        try await withFixture { session, configDir in
            let other = try await Session.create(configPath: configDir)
            defer { Task { await other.close() } }

            let id1 = try await session.getRuntimeId()
            let id2 = try await other.getRuntimeId()
            #expect(id1.value == id2.value)
        }
    }
}

// MARK: - Client transport

@Suite struct ClientTests {

    // Run sanity check with the default API protocol transport (unix domain socket on platforms that
    // support it, TCP on loopback otherwise)
    @Test func sanityCheckDefault() async throws {
        try await withTempDir { tempDir in
            try await sanityCheck(configDir: tempDir.appendingPathComponent("config").path)
        }
    }

    // Run sanity check with TCP on loopback as the API protocol transport.
    @Test func sanityCheckTcp() async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path
            try writeServiceEndpoint(
                "tcp://127.0.0.1:0?auth_key=\(randomHex(32))",
                configDir: configDir
            )

            try await sanityCheck(configDir: configDir)
        }
    }

    // Run sanity check with unix domain socket at custom location as the API protocol transport.
    @Test func sanityCheckUnixCustomPath() async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path
            let socketDir = tempDir.appendingPathComponent("sockets").path
            try FileManager.default.createDirectory(
                atPath: socketDir,
                withIntermediateDirectories: true
            )

            try writeServiceEndpoint(
                "unix://\(socketDir)/ouisync.sock",
                configDir: configDir
            )

            try await sanityCheck(configDir: configDir)

            #expect(!FileManager.default.fileExists(
                atPath: (configDir as NSString).appendingPathComponent("local_endpoint.sock")
            ))
        }
    }

    // Run sanity check with TCP on loopback passed explicitly to `OuisyncService.start`.
    @Test func sanityCheckTcpExplicit() async throws {
        try await withTempDir { tempDir in
            try await sanityCheck(
                configDir: tempDir.appendingPathComponent("config").path,
                localEndpoint: "tcp://127.0.0.1:0?auth_key=\(randomHex(32))"
            )
        }
    }

    // Run sanity check with unix domain socket at custom location passed explicitly to
    // `OuisyncService.start`.
    @Test func sanityCheckUnixExplicit() async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path
            let socketDir = tempDir.appendingPathComponent("sockets").path
            try FileManager.default.createDirectory(
                atPath: socketDir,
                withIntermediateDirectories: true
            )

            try await sanityCheck(
                configDir: configDir,
                localEndpoint: "unix://\(socketDir)/ouisync.sock"
            )

            #expect(!FileManager.default.fileExists(
                atPath: (configDir as NSString).appendingPathComponent("local_endpoint.sock")
            ))
        }
    }

    // A leftover socket file in the config dir doesn't shadow the endpoint in
    // `local_endpoint.conf`.
    @Test func staleUnixSocketIgnored() async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path
            try FileManager.default.createDirectory(
                atPath: configDir,
                withIntermediateDirectories: true
            )
            FileManager.default.createFile(
                atPath: (configDir as NSString).appendingPathComponent("local_endpoint.sock"),
                contents: nil
            )

            try await sanityCheck(
                configDir: configDir,
                localEndpoint: "tcp://127.0.0.1:0?auth_key=\(randomHex(32))"
            )
        }
    }

    // Explicitly passed endpoint takes precedence over the one in `local_endpoint.conf`.
    @Test func explicitEndpointOverridesConfig() async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path

            // Endpoint in the config file is invalid so the service would fail to start if it used
            // it.
            try writeServiceEndpoint("bogus://", configDir: configDir)

            try await sanityCheck(
                configDir: configDir,
                localEndpoint: "tcp://127.0.0.1:0?auth_key=\(randomHex(32))"
            )
        }
    }

    // Starting the service with malformed endpoint must fail.
    @Test(arguments: [
        "",
        "127.0.0.1:0",
        "bogus://",
        "tcp://127.0.0.1:0",
        "tcp://127.0.0.1:0?auth_key=xyz",
    ])
    func startInvalidEndpoint(endpoint: String) async throws {
        try await withTempDir { tempDir in
            await #expect(throws: OuisyncError.InvalidInput.self) {
                let service = try await OuisyncService.start(
                    configDir: tempDir.appendingPathComponent("config").path,
                    localEndpoint: endpoint
                )
                try? await service.stop()
            }
        }
    }

    // Connecting to TCP service endpoint with missing or zero port must fail.
    @Test(arguments: ["127.0.0.1", "127.0.0.1:0", "[::1]", "[::1]:0"])
    func connectTcpInvalidPort(endpoint: String) async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path
            try writeServiceEndpoint(
                "tcp://\(endpoint)?auth_key=\(randomHex(32))",
                configDir: configDir
            )

            let error = await #expect(throws: OuisyncError.InvalidData.self) {
                _ = try await Session.create(configPath: configDir)
            }
            #expect(error?.message?.contains("port") == true)
        }
    }

    // Connecting to a service that uses a different API protocol version must fail.
    @Test func connectUnsupportedProtocolVersion() async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path

            // Fake service which responds with an unsupported protocol version.
            let server = try await FakeServer.start(
                respondWith: UInt64(apiProtocolVersion) + 1
            )
            defer { server.stop() }

            try writeServiceEndpoint(
                "tcp://127.0.0.1:\(server.port)?auth_key=\(randomHex(32))",
                configDir: configDir
            )

            await #expect(throws: OuisyncError.Unsupported.self) {
                _ = try await Session.create(configPath: configDir)
            }

            #expect(server.clientVersions == [UInt64(apiProtocolVersion)])
        }
    }

    // Connecting to a non-existing service must fail and not hang.
    @Test func connectRefused() async throws {
        try await withTempDir { tempDir in
            let configDir = tempDir.appendingPathComponent("config").path
            let socketDir = tempDir.appendingPathComponent("sockets").path
            try FileManager.default.createDirectory(
                atPath: socketDir,
                withIntermediateDirectories: true
            )

            try writeServiceEndpoint(
                "unix://\(socketDir)/missing.sock",
                configDir: configDir
            )

            await #expect(throws: OuisyncError.ConnectionRefused.self) {
                _ = try await Session.create(configPath: configDir)
            }
        }
    }
}

private func sanityCheck(configDir: String, localEndpoint: String? = nil) async throws {
    let service = try await OuisyncService.start(configDir: configDir, localEndpoint: localEndpoint)

    do {
        let session = try await Session.create(configPath: configDir)
        do {
            _ = try await session.getStoreDirs()
        } catch {
            await session.close()
            throw error
        }
        await session.close()
    } catch {
        try? await service.stop()
        throw error
    }

    try await service.stop()
}

// Creates a temporary directory, passes it to `body` and removes it afterwards.
//
// Uses a short path under `/tmp` (instead of `FileManager.temporaryDirectory` which is quite long on
// macOS) so that unix socket paths inside it fit into the `sun_path` limit (104 bytes).
private func withTempDir(_ body: (URL) async throws -> Void) async throws {
    let name = "ouisync-" + UUID().uuidString.prefix(8)
    let tempDir = URL(fileURLWithPath: "/tmp").appendingPathComponent(name)
    try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: tempDir) }

    try await body(tempDir)
}

private func writeServiceEndpoint(_ endpoint: String, configDir: String) throws {
    try FileManager.default.createDirectory(atPath: configDir, withIntermediateDirectories: true)
    let data = try JSONEncoder().encode(endpoint)
    try data.write(to: URL(fileURLWithPath: configDir).appendingPathComponent("local_endpoint.conf"))
}

private func randomHex(_ count: Int) -> String {
    (0..<count).map { _ in String(format: "%02x", UInt8.random(in: 0...255)) }.joined()
}

// Fake service which reads the client's protocol version, responds with a fixed version and closes
// the connection.
private final class FakeServer: @unchecked Sendable {
    private let listener: NWListener
    private let queue = DispatchQueue(label: "FakeServer")
    private let response: UInt64
    private var _clientVersions: [UInt64] = []

    private init(listener: NWListener, response: UInt64) {
        self.listener = listener
        self.response = response
    }

    var port: UInt16 { listener.port!.rawValue }

    var clientVersions: [UInt64] { queue.sync { _clientVersions } }

    static func start(respondWith version: UInt64) async throws -> FakeServer {
        let params = NWParameters.tcp
        params.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        let server = FakeServer(listener: try NWListener(using: params), response: version)

        server.listener.newConnectionHandler = { [server] conn in
            server.handle(conn)
        }

        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
            server.listener.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    server.listener.stateUpdateHandler = nil
                    cont.resume()
                case .failed(let error):
                    server.listener.stateUpdateHandler = nil
                    cont.resume(throwing: error)
                default:
                    break
                }
            }
            server.listener.start(queue: server.queue)
        }

        return server
    }

    func stop() {
        listener.cancel()
    }

    private func handle(_ conn: NWConnection) {
        conn.start(queue: queue)
        conn.receive(minimumIncompleteLength: 8, maximumLength: 8) { [self] data, _, _, _ in
            guard let data, data.count == 8 else {
                conn.cancel()
                return
            }

            _clientVersions.append(data.reduce(0) { ($0 << 8) | UInt64($1) })

            var reply = response.bigEndian
            let replyData = withUnsafeBytes(of: &reply) { Data($0) }
            conn.send(content: replyData, completion: .contentProcessed { _ in conn.cancel() })
        }
    }
}
