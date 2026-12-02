package org.equalitie.ouisync.session

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runTest
import org.equalitie.ouisync.service.Service
import org.equalitie.ouisync.service.initLog
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.IOException
import java.net.InetAddress
import java.net.ServerSocket
import kotlin.concurrent.thread
import kotlin.io.path.createTempDirectory
import kotlin.test.AfterTest
import kotlin.test.BeforeTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.fail
import kotlin.time.Duration.Companion.seconds

class ClientTest {
    lateinit var tempDir: File

    @BeforeTest
    fun setup() {
        tempDir = File(createTempDirectory().toString())
        initLog()
    }

    @AfterTest
    fun teardown() {
        tempDir.deleteRecursively()
    }

    @Test
    fun disconnect() = runTest {
        val configDir = "$tempDir/config"
        val service = Service.start(configDir)
        val client = Client.connect(configDir)

        val response = client.invoke(Request.SessionGetStoreDirs)
        assertEquals(Response.Paths(emptyList()), response)

        service.stop()

        try {
            client.invoke(Request.SessionGetStoreDirs)
            fail("unexpected success")
        } catch (e: IOException) {}
    }

    @Test
    fun customUnixSocketPath() = runTest {
        // Unix domain sockets are not supported by the service on Windows.
        if (System.getProperty("os.name").startsWith("Windows")) {
            return@runTest
        }

        val configDir = File(tempDir, "config").apply { mkdirs() }
        val socketDir = File(tempDir, "sockets").apply { mkdirs() }

        File(configDir, "local_endpoint.conf")
            .writeText("\"unix://${File(socketDir, "ouisync.sock").path}\"")

        val service = Service.start(configDir.path)

        try {
            val client = Client.connect(configDir.path)

            try {
                assertEquals(Response.Paths(emptyList()), client.invoke(Request.SessionGetStoreDirs))
            } finally {
                client.close()
            }
        } finally {
            service.stop()
        }

        assertFalse(File(configDir, "local_endpoint.sock").exists())
    }

    @Test
    fun explicitTcpEndpoint() = runTest {
        val configDir = File(tempDir, "config")
        sanityCheck(configDir.path, "tcp://127.0.0.1:0?auth_key=${"00".repeat(32)}")
    }

    @Test
    fun explicitUnixEndpoint() = runTest {
        // Unix domain sockets are not supported by the service on Windows.
        if (System.getProperty("os.name").startsWith("Windows")) {
            return@runTest
        }

        val configDir = File(tempDir, "config")
        val socketDir = File(tempDir, "sockets").apply { mkdirs() }

        sanityCheck(configDir.path, "unix://${File(socketDir, "ouisync.sock").path}")

        assertFalse(File(configDir, "local_endpoint.sock").exists())
    }

    // A leftover socket file in the config dir doesn't shadow the endpoint in
    // `local_endpoint.conf`.
    @Test
    fun staleUnixSocketIgnored() = runTest {
        val configDir = File(tempDir, "config").apply { mkdirs() }
        File(configDir, "local_endpoint.sock").createNewFile()

        sanityCheck(configDir.path, "tcp://127.0.0.1:0?auth_key=${"00".repeat(32)}")
    }

    // Explicitly passed endpoint takes precedence over the one in `local_endpoint.conf`.
    @Test
    fun explicitEndpointOverridesConfig() = runTest {
        val configDir = File(tempDir, "config").apply { mkdirs() }

        // Endpoint in the config file is invalid so the service would fail to start if it used it.
        File(configDir, "local_endpoint.conf").writeText("\"bogus://\"")

        sanityCheck(configDir.path, "tcp://127.0.0.1:0?auth_key=${"00".repeat(32)}")
    }

    @Test
    fun startInvalidEndpoint() = runTest {
        val configDir = File(tempDir, "config")

        val endpoints =
            listOf(
                "",
                "127.0.0.1:0",
                "bogus://",
                "tcp://127.0.0.1:0",
                "tcp://127.0.0.1:0?auth_key=xyz",
            )

        for (endpoint in endpoints) {
            assertFailsWith<OuisyncException.InvalidInput>("endpoint: $endpoint") {
                Service.start(configDir.path, localEndpoint = endpoint).stop()
            }
        }
    }

    private suspend fun sanityCheck(configDir: String, localEndpoint: String) {
        val service = Service.start(configDir, localEndpoint = localEndpoint)

        try {
            val client = Client.connect(configDir)

            try {
                assertEquals(Response.Paths(emptyList()), client.invoke(Request.SessionGetStoreDirs))
            } finally {
                client.close()
            }
        } finally {
            service.stop()
        }
    }

    @Test
    fun connectTcpInvalidPort() = runTest {
        val configDir = File(tempDir, "config").apply { mkdirs() }
        val authKey = "00".repeat(32)

        for (endpoint in listOf("127.0.0.1", "127.0.0.1:0", "[::1]", "[::1]:0")) {
            File(configDir, "local_endpoint.conf").writeText("\"tcp://$endpoint?auth_key=$authKey\"")

            // The endpoint is read on every connection attempt and an invalid one is retried (the
            // service might not have written the actual port yet), so the error surfaces once the
            // timeout expires.
            assertFailsWith<IllegalArgumentException>("endpoint: $endpoint") {
                Client.connect(configDir.path, timeout = 1.seconds)
            }
        }
    }

    @Test
    fun connectUnsupportedProtocolVersion() = runTest {
        val configDir = File(tempDir, "config").apply { mkdirs() }
        val authKey = "00".repeat(32)

        // Fake service which responds with an unsupported protocol version.
        //
        // NOTE: Bind to 127.0.0.1 explicitly because `InetAddress.getLoopbackAddress()` returns the
        // IPv6 loopback on Android.
        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { server ->
            var clientVersion: Long? = null

            val serverThread = thread {
                try {
                    server.accept().use { socket ->
                        val input = DataInputStream(socket.getInputStream())
                        val output = DataOutputStream(socket.getOutputStream())

                        clientVersion = input.readLong()
                        output.writeLong(API_PROTOCOL_VERSION.toLong() + 1)
                        output.flush()
                    }
                } catch (_: IOException) {
                    // Server closed before the client connected. The test fails on the assertion
                    // below.
                }
            }

            File(configDir, "local_endpoint.conf")
                .writeText("\"tcp://127.0.0.1:${server.localPort}?auth_key=$authKey\"")

            assertFailsWith<OuisyncException.Unsupported> {
                Client.connect(configDir.path, timeout = 10.seconds)
            }

            serverThread.join()
            assertEquals(API_PROTOCOL_VERSION.toLong(), clientVersion)
        }
    }

    @Test
    fun cancelSubscription() = runTest {
        val configDir = "$tempDir/config"
        val service = Service.start(configDir)
        val client = Client.connect(configDir)

        try {
            // Message ids are allocated sequentially starting from 0 and `connect` doesn't consume
            // any, so the ids of the requests below are known in advance.

            // id 0
            val job0 = launchSubscription(client)

            // Cancelling the collection sends `Cancel` for the subscription (id 1) and waits for the
            // response.
            job0.cancelAndJoin()

            // id 2: The subscription has already been cancelled so there is nothing to remove.
            assertEquals(Response.Bool(false), client.invoke(Request.Cancel(MessageId(0))))

            // Control case to verify the message id assumptions: cancelling an active subscription
            // removes it.

            // id 3
            val job3 = launchSubscription(client)

            // id 4
            assertEquals(Response.Bool(true), client.invoke(Request.Cancel(MessageId(3))))

            job3.cancelAndJoin()
        } finally {
            client.close()
            service.stop()
        }
    }

    // While connecting, the client re-reads the endpoint file on every attempt, so it connects to
    // the port the service actually listens on even when the file was stale at first.
    @OptIn(kotlin.ExperimentalStdlibApi::class)
    @Test
    fun connectWithStaleEndpoint() = runTest {
        val configDir = "$tempDir/config"
        File(configDir).mkdirs()

        // Port 0 can't be connected to. The service binds to a random port instead and writes it to
        // the file (keeping the auth key).
        val authKey = ByteArray(32) { it.toByte() }.toHexString()
        writeTcpEndpoint(configDir, 0, authKey)

        val client = async { Client.connect(configDir, timeout = 10.seconds) }
        // Let the client read the (stale) endpoint file before the service rewrites it.
        testScheduler.runCurrent()

        val service = Service.start(configDir)

        try {
            val response = client.await().invoke(Request.SessionGetStoreDirs)
            assertEquals(Response.Paths(emptyList()), response)
        } finally {
            service.stop()
        }
    }

    // Connecting before the service has been started for the first time (so the endpoint file
    // doesn't exist yet) waits for the service.
    @Test
    fun connectBeforeServiceStarted() = runTest {
        val configDir = "$tempDir/config"

        val client = async { Client.connect(configDir, timeout = 10.seconds) }
        testScheduler.runCurrent()

        val service = Service.start(configDir)

        try {
            val response = client.await().invoke(Request.SessionGetStoreDirs)
            assertEquals(Response.Paths(emptyList()), response)
        } finally {
            service.stop()
        }
    }

    // A connection closed by the service during authentication (e.g. because the service is being
    // stopped) is a connection error, so it's retried like any other.
    @OptIn(kotlin.ExperimentalStdlibApi::class)
    @Test
    fun connectionClosedDuringAuthentication() = runTest {
        val configDir = "$tempDir/config"
        File(configDir).mkdirs()

        // Fake service which negotiates the protocol version, reads the client's challenge and then
        // closes the connection. Reading it first makes the close clean, so the client sees the end
        // of the stream (not a reset).
        //
        // NOTE: Bind to 127.0.0.1 explicitly because `InetAddress.getLoopbackAddress()` returns the
        // IPv6 loopback on Android.
        val server = ServerSocket(0, 50, InetAddress.getByName("127.0.0.1"))
        val serverThread = thread {
            try {
                while (true) {
                    server.accept().use { socket ->
                        val input = DataInputStream(socket.getInputStream())
                        val output = DataOutputStream(socket.getOutputStream())

                        input.readLong()
                        output.writeLong(API_PROTOCOL_VERSION.toLong())
                        output.flush()

                        input.readNBytes(256)
                    }
                }
            } catch (e: IOException) {}
        }

        val authKey = ByteArray(32) { it.toByte() }.toHexString()
        writeTcpEndpoint(configDir, server.localPort, authKey)

        try {
            Client.connect(configDir, timeout = 1.seconds)
            fail("unexpected success")
        } catch (e: IOException) {} finally {
            server.close()
            serverThread.join()
        }
    }

    // Subscribes to network events and returns the job collecting them, once the subscription has
    // been confirmed by the service.
    private suspend fun TestScope.launchSubscription(client: Client): Job {
        val subscribed = CompletableDeferred<Unit>()
        val job = launch {
            client.subscribe(Request.SessionSubscribeToNetwork).collect { subscribed.complete(Unit) }
        }

        subscribed.await()

        return job
    }
}

private fun writeTcpEndpoint(configDir: String, port: Int, authKey: String) {
    File("$configDir/local_endpoint.conf").writeText(""""tcp://127.0.0.1:$port?auth_key=$authKey"""")
}
