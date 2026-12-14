package org.equalitie.ouisync.android

import android.content.BroadcastReceiver
import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.database.ContentObserver
import android.database.Cursor
import android.os.Handler
import android.provider.DocumentsContract
import android.util.Log
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.runBlocking
import org.equalitie.ouisync.service.Service
import org.equalitie.ouisync.service.initLog
import org.equalitie.ouisync.session.AccessMode
import org.equalitie.ouisync.session.EntryType
import org.equalitie.ouisync.session.Session
import org.equalitie.ouisync.session.close
import org.equalitie.ouisync.session.create
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.random.Random
import kotlin.time.Clock
import kotlin.time.Duration
import kotlin.time.Duration.Companion.seconds

@RunWith(AndroidJUnit4::class)
class OuisyncProviderTest {
    companion object {
        private val TAG = OuisyncProviderTest::class.simpleName
        private const val AUTHORITY = "org.equalitie.ouisync.android.test.provider"
    }

    private lateinit var context: Context
    private lateinit var contentResolver: ContentResolver
    private lateinit var tempDir: File

    private val configDir: String
        get() = "${tempDir.path}/config"

    private val storeDir: String
        get() = "${tempDir.path}/store"

    @Before
    fun setUp() {
        context = InstrumentationRegistry.getInstrumentation().targetContext
        contentResolver = context.contentResolver

        tempDir = context.getDir(randomString(16), 0)

        runBlocking { context.setConfigPath(configDir) }

        initLog()
        startService()
    }

    @After
    fun tearDown() {
        stopService()
        tempDir.deleteRecursively()
    }

    @Test
    fun testQueryRoots() {
        val uri = DocumentsContract.buildRootsUri(AUTHORITY)

        contentResolver.query(uri, null, null, null, null)!!.use { cursor ->
            assertEquals(1, cursor.count)

            assertTrue(cursor.moveToFirst())

            assertEquals(
                "default",
                cursor.getString(DocumentsContract.Root.COLUMN_ROOT_ID),
            )
            assertEquals(
                "repos",
                cursor.getString(DocumentsContract.Root.COLUMN_DOCUMENT_ID),
            )
            assertEquals(
                R.mipmap.ouisync_provider_root_icon,
                cursor.getInt(DocumentsContract.Root.COLUMN_ICON),
            )
            assertEquals(
                DocumentsContract.Root.MIME_TYPE_ITEM,
                cursor.getString(DocumentsContract.Root.COLUMN_MIME_TYPES),
            )
            assertEquals(
                "Ouisync",
                cursor.getString(DocumentsContract.Root.COLUMN_TITLE),
            )
        }
    }

    @Test
    fun testQueryRepos() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo")
            createRepository("bar")
        }

        contentResolver
            .query(DocumentsContract.buildDocumentUri(AUTHORITY, "repos"), null, null, null, null)!!
            .use { cursor ->
                assertEquals(1, cursor.count)

                assertTrue(cursor.moveToFirst())
                assertEquals(
                    "repos",
                    cursor.getString(DocumentsContract.Document.COLUMN_DOCUMENT_ID),
                )
                assertEquals(
                    "Repositories",
                    cursor.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME),
                )
                assertEquals(
                    DocumentsContract.Document.MIME_TYPE_DIR,
                    cursor.getString(DocumentsContract.Document.COLUMN_MIME_TYPE),
                )
            }

        contentResolver
            .query(
                DocumentsContract.buildChildDocumentsUri(AUTHORITY, "repos"),
                null,
                null,
                null,
                null,
            )!!
            .use { cursor ->
                assertEquals(2, cursor.count)

                assertTrue(cursor.moveToFirst())
                assertEquals(
                    "bar/",
                    cursor.getString(DocumentsContract.Document.COLUMN_DOCUMENT_ID),
                )
                assertEquals(
                    "bar",
                    cursor.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME),
                )
                assertEquals(
                    DocumentsContract.Document.MIME_TYPE_DIR,
                    cursor.getString(DocumentsContract.Document.COLUMN_MIME_TYPE),
                )

                assertTrue(cursor.moveToNext())
                assertEquals(
                    "foo/",
                    cursor.getString(DocumentsContract.Document.COLUMN_DOCUMENT_ID),
                )
                assertEquals(
                    "foo",
                    cursor.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME),
                )
                assertEquals(
                    DocumentsContract.Document.MIME_TYPE_DIR,
                    cursor.getString(DocumentsContract.Document.COLUMN_MIME_TYPE),
                )
            }
    }

    @Test
    fun testQueryEmptyDirectory() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo")
        }

        contentResolver
            .query(
                DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/"),
                null,
                null,
                null,
                null,
            )!!
            .use { cursor -> assertEquals(0, cursor.count) }
    }

    @Test
    fun testQueryNonEmptyDirectory() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").apply {
                createDirectory("a")
                createFile("b.txt").apply {
                    write(0, "hello world".toByteArray())
                    close()
                }
            }
        }

        contentResolver
            .query(
                DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/"),
                null,
                null,
                null,
                null,
            )!!
            .use { cursor ->
                assertEquals(2, cursor.count)

                assertTrue(cursor.moveToFirst())
                assertEquals("a", cursor.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME))
                assertEquals("foo/a", cursor.getString(DocumentsContract.Document.COLUMN_DOCUMENT_ID))
                assertEquals(
                    DocumentsContract.Document.MIME_TYPE_DIR,
                    cursor.getString(DocumentsContract.Document.COLUMN_MIME_TYPE),
                )

                assertTrue(cursor.moveToNext())
                assertEquals("b.txt", cursor.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME))
                assertEquals("foo/b.txt", cursor.getString(DocumentsContract.Document.COLUMN_DOCUMENT_ID))
                assertEquals("text/plain", cursor.getString(DocumentsContract.Document.COLUMN_MIME_TYPE))
            }
    }

    @Test
    fun testQueryBlindRepo() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").setAccessMode(AccessMode.BLIND)
        }

        contentResolver
            .query(
                DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/"),
                null,
                null,
                null,
                null,
            )!!
            .use { cursor ->
                assertEquals(0, cursor.count)
                assertEquals(
                    "This repository is locked",
                    cursor.getExtras().getString(DocumentsContract.EXTRA_INFO),
                )
            }
    }

    @Test
    fun testReadFile() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").apply {
                createFile("a.txt").apply {
                    write(0, "hello world".toByteArray())
                    close()
                }
            }
        }

        val uri = DocumentsContract.buildDocumentUri(AUTHORITY, "foo/a.txt")
        contentResolver.openInputStream(uri)!!.use { stream ->
            val content = readAllBytes(stream).decodeToString()
            assertEquals("hello world", content)
        }
    }

    // Starting the service while it's already running (which happens e.g. every time the app is
    // resumed) must not break files that are currently open through the provider.
    @Test
    fun testReadFileAcrossServiceStart() {
        val chunkSize = 64 * 1024
        val mib = 1024 * 1024
        val content = Random.Default.nextBytes(8 * mib)

        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").apply {
                createFile("a.dat").apply {
                    for (offset in content.indices step chunkSize) {
                        write(offset.toLong(), content.copyOfRange(offset, offset + chunkSize))
                    }
                    close()
                }
            }
        }

        val uri = DocumentsContract.buildDocumentUri(AUTHORITY, "foo/a.dat")

        contentResolver.openFileDescriptor(uri, "r")!!.use { fd ->
            FileInputStream(fd.fileDescriptor).channel.use { channel ->
                fun readAt(offset: Int): ByteArray {
                    val buffer = ByteBuffer.allocate(16)
                    channel.read(buffer, offset.toLong())
                    return buffer.array()
                }

                // Open the file in the provider.
                assertArrayEquals(content.copyOfRange(0, 16), readAt(0))

                startService()

                // The provider handles the start broadcast asynchronously, so keep reading for a
                // while. Each read is at an offset not read before so it's not served from cache.
                for (i in 1 until 8) {
                    Thread.sleep(250)

                    val offset = i * mib
                    assertArrayEquals(content.copyOfRange(offset, offset + 16), readAt(offset))
                }
            }
        }
    }

    @Test
    fun testCreateDirectory() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo")
        }

        // Check creating documents is supported by the root...
        contentResolver
            .query(DocumentsContract.buildRootsUri(AUTHORITY), null, null, null, null)!!
            .use { cursor ->
                assertTrue(cursor.moveToFirst())
                assertNotEquals(
                    0,
                    cursor.getInt(DocumentsContract.Root.COLUMN_FLAGS) and
                        DocumentsContract.Root.FLAG_SUPPORTS_CREATE,
                )
            }

        // ...and also by the parent directory.
        contentResolver
            .query(
                DocumentsContract.buildDocumentUri(AUTHORITY, "foo/"),
                null,
                null,
                null,
                null,
            )!!
            .use { cursor ->
                assertTrue(cursor.moveToFirst())
                assertNotEquals(
                    0,
                    cursor.getInt(DocumentsContract.Document.COLUMN_FLAGS) and
                        DocumentsContract.Document.FLAG_DIR_SUPPORTS_CREATE,
                )
            }

        val newUri =
            contentResolver
                .query(
                    DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/"),
                    null,
                    null,
                    null,
                    null,
                )!!
                .use { cursor ->
                    // Create the directory and wait for the notification
                    waitForNotification(cursor) {
                        DocumentsContract.createDocument(
                            contentResolver,
                            DocumentsContract.buildDocumentUri(AUTHORITY, "foo/"),
                            DocumentsContract.Document.MIME_TYPE_DIR,
                            "bar",
                        )
                    }
                }

        assertEquals(DocumentsContract.buildDocumentUri(AUTHORITY, "foo/bar"), newUri)

        withSession {
            findRepository("foo").apply {
                val entries = readDirectory("")
                assertEquals(1, entries.size)
                assertEquals("bar", entries[0].name)
                assertEquals(EntryType.DIRECTORY, entries[0].entryType)
            }
        }
    }

    @Test
    fun testCreateAndWriteFile() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo")
        }

        val newUri =
            contentResolver
                .query(
                    DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/"),
                    null,
                    null,
                    null,
                    null,
                )!!
                .use { cursor ->
                    waitForNotification(cursor) {
                        DocumentsContract.createDocument(
                            contentResolver,
                            DocumentsContract.buildDocumentUri(AUTHORITY, "foo/"),
                            "text/plain",
                            "bar.txt",
                        )
                    }
                }

        assertEquals(
            DocumentsContract.buildDocumentUri(AUTHORITY, "foo/bar.txt"),
            newUri,
        )

        contentResolver.openOutputStream(newUri!!)!!.use { stream ->
            stream.write("hello world".toByteArray())
            stream.flush()
        }

        // HACK: There doesn't seem to be any way to wait until the previous write has completed.
        // Using `repeatUntilSuccess` to work around that.
        repeatUntilSuccess {
            contentResolver.openInputStream(newUri)!!.use { stream ->
                val content = readAllBytes(stream).decodeToString()
                assertEquals("hello world", content)
            }
        }
    }

    @Test
    fun testDeleteFile() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").apply {
                createFile("a.txt").apply {
                    write(0, "this is a".toByteArray())
                    close()
                }

                createFile("b.txt").apply {
                    write(0, "this is b".toByteArray())
                    close()
                }
            }
        }

        val parentUri = DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/")

        contentResolver.query(parentUri, null, null, null, null)!!.use { cursor ->
            assertTrue(cursor.moveToFirst())
            assertEquals("a.txt", cursor.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME))

            // Check the file supports delete
            assertNotEquals(
                0,
                cursor.getInt(DocumentsContract.Document.COLUMN_FLAGS) and
                    DocumentsContract.Document.FLAG_SUPPORTS_DELETE,
            )

            val fileId = cursor.getString(DocumentsContract.Document.COLUMN_DOCUMENT_ID)
            val fileUri = DocumentsContract.buildDocumentUri(AUTHORITY, fileId)

            // Delete the file and wait for the notification
            val result =
                waitForNotification(cursor) { DocumentsContract.deleteDocument(contentResolver, fileUri) }

            assertTrue(result)
        }

        withSession {
            findRepository("foo").apply {
                val entries = readDirectory("")
                assertEquals(1, entries.size)
                assertEquals("b.txt", entries[0].name)
            }
        }
    }

    @Test
    fun testCopyFile() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").apply {
                createDirectory("a")
                createDirectory("b")

                createFile("a/hello.txt").apply {
                    write(0, "hello world".toByteArray())
                    close()
                }
            }
        }

        // Copy is not directly supported but can be performed by reading from the source file and
        // writing to the destination file.
        val srcMime =
            contentResolver
                .query(
                    DocumentsContract.buildDocumentUri(AUTHORITY, "foo/a/hello.txt"),
                    null,
                    null,
                    null,
                    null,
                )!!
                .use { cursor ->
                    assertTrue(cursor.moveToFirst())
                    assertEquals(
                        0,
                        cursor.getInt(DocumentsContract.Document.COLUMN_FLAGS) and
                            DocumentsContract.Document.FLAG_SUPPORTS_COPY,
                    )

                    cursor.getString(DocumentsContract.Document.COLUMN_MIME_TYPE)
                }

        val srcUri = DocumentsContract.buildDocumentUri(AUTHORITY, "foo/a/hello.txt")
        val dstUri =
            DocumentsContract.createDocument(
                contentResolver,
                DocumentsContract.buildDocumentUri(AUTHORITY, "foo/b"),
                srcMime,
                "hello.txt",
            )

        contentResolver.openInputStream(srcUri)!!.use { srcStream ->
            contentResolver.openOutputStream(dstUri!!, "w")!!.use { dstStream ->
                transferTo(srcStream, dstStream)
                dstStream.flush()
            }
        }

        contentResolver.openInputStream(srcUri)!!.use { srcStream ->
            contentResolver.openInputStream(dstUri!!)!!.use { dstStream ->
                val srcContent = readAllBytes(srcStream).decodeToString()
                val dstContent = readAllBytes(dstStream).decodeToString()

                assertEquals(srcContent, dstContent)
            }
        }
    }

    @Test
    fun testRenameFile() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").apply { createFile("bar.txt").close() }
        }

        contentResolver
            .query(
                DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/"),
                null,
                null,
                null,
                null,
            )!!
            .use { cursor ->
                assertTrue(cursor.moveToFirst())

                assertNotEquals(
                    0,
                    cursor.getInt(DocumentsContract.Document.COLUMN_FLAGS) and
                        DocumentsContract.Document.FLAG_SUPPORTS_RENAME,
                )

                waitForNotification(cursor) {
                    DocumentsContract.renameDocument(
                        contentResolver,
                        DocumentsContract.buildDocumentUri(AUTHORITY, "foo/bar.txt"),
                        "baz.txt",
                    )
                }
            }

        withSession {
            findRepository("foo").apply {
                val entries = readDirectory("")
                assertEquals(1, entries.size)
                assertEquals("baz.txt", entries[0].name)
            }
        }
    }

    @Test
    fun testMoveFile() {
        withSession {
            setStoreDirs(listOf(storeDir))
            createRepository("foo").apply {
                createDirectory("src")
                createDirectory("dst")

                createFile("src/a.txt").close()
            }
        }

        val newUri =
            contentResolver
                .query(
                    DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/src"),
                    null,
                    null,
                    null,
                    null,
                )!!
                .use { srcCursor ->
                    contentResolver
                        .query(
                            DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/dst"),
                            null,
                            null,
                            null,
                            null,
                        )!!
                        .use { dstCursor ->
                            assertTrue(srcCursor.moveToFirst())
                            assertNotEquals(
                                0,
                                srcCursor.getInt(DocumentsContract.Document.COLUMN_FLAGS) and
                                    DocumentsContract.Document.FLAG_SUPPORTS_MOVE,
                            )

                            waitForNotification(srcCursor, dstCursor) {
                                DocumentsContract.moveDocument(
                                    contentResolver,
                                    DocumentsContract.buildDocumentUri(AUTHORITY, "foo/src/a.txt"),
                                    DocumentsContract.buildDocumentUri(AUTHORITY, "foo/src"),
                                    DocumentsContract.buildDocumentUri(AUTHORITY, "foo/dst"),
                                )
                            }
                        }
                }

        assertEquals(
            DocumentsContract.buildDocumentUri(AUTHORITY, "foo/dst/a.txt"),
            newUri,
        )

        withSession {
            findRepository("foo").apply {
                val srcEntries = readDirectory("src")
                val dstEntries = readDirectory("dst")

                assertTrue(srcEntries.isEmpty())
                assertEquals(1, dstEntries.size)
                assertEquals("a.txt", dstEntries[0].name)
            }
        }
    }

    @Test
    fun testNotifyOnSync() {
        // Create repo and bind the network listener
        val (addr, token) =
            withSession {
                setStoreDirs(listOf(storeDir))
                bindNetwork(listOf("quic/127.0.0.1:0"))
                val addr = getLocalListenerAddrs().first()

                val repo = createRepository("foo")
                val token = repo.share(AccessMode.WRITE)

                Pair(addr, token)
            }

        val fileName = "a.txt"
        val fileContent = "hello world"
        val fileUri = DocumentsContract.buildDocumentUri(AUTHORITY, "foo/$fileName")

        // Create remote peer, connect to it and share the repo with it
        val peer = runBlocking {
            RemotePeer.create(context).apply {
                session.createRepository("foo", token = token)
                session.bindNetwork(listOf("quic/127.0.0.1:0"))
                session.addUserProvidedPeers(listOf(addr))
            }
        }

        try {
            contentResolver
                .query(
                    DocumentsContract.buildChildDocumentsUri(AUTHORITY, "foo/"),
                    null,
                    null,
                    null,
                    null,
                )!!
                .use { cursor ->
                    assertEquals(0, cursor.count)

                    // Change the repo content by the remote peer and wait until we receive the changes.
                    val latch = CountDownLatch(0)
                    val observer =
                        object : ContentObserver(Handler(context.mainLooper)) {
                            override fun onChange(selfChange: Boolean) {
                                try {
                                    contentResolver.openInputStream(fileUri)?.use { stream ->
                                        val content = readAllBytes(stream).decodeToString()
                                        if (content == fileContent) {
                                            latch.countDown()
                                        } else {
                                            Log.d(TAG, "ContentObserver: content doesn't match")
                                        }
                                    }
                                } catch (e: Exception) {
                                    Log.d(TAG, "ContentObserver: openInputStream failed: $e")
                                }
                            }
                        }

                    cursor.registerContentObserver(observer)

                    runBlocking {
                        peer.session.findRepository("foo").apply {
                            createFile(fileName).apply {
                                write(0, fileContent.toByteArray())
                                close()
                            }
                        }
                    }

                    assertTrue(latch.await(30, TimeUnit.SECONDS))
                }
        } finally {
            runBlocking { peer.destroy() }
        }
    }

    @Test
    fun testType() {
        assertEquals(
            "text/plain",
            contentResolver.getType(DocumentsContract.buildDocumentUri(AUTHORITY, "foo/bar/baz.txt")),
        )
        assertEquals(
            "image/jpeg",
            contentResolver.getType(DocumentsContract.buildDocumentUri(AUTHORITY, "foo/bar.jpg")),
        )
    }

    // Creates a temporary Ouisync Session and pass it to the given block.
    private fun <R> withSession(block: suspend Session.() -> R): R = runBlocking {
        val session = Session.create(context.getConfigPath())

        try {
            session.block()
        } finally {
            session.close()
        }
    }

    // Starts the OuisyncService
    private fun startService() {
        val latch = CountDownLatch(1)
        val receiver =
            object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    latch.countDown()
                }
            }

        context.registerReceiver(
            receiver,
            IntentFilter(OuisyncService.ACTION_STARTED),
            Context.RECEIVER_NOT_EXPORTED,
        )

        try {
            context.startService(Intent(context, OuisyncService::class.java))
            latch.await(30, TimeUnit.SECONDS)
        } finally {
            context.unregisterReceiver(receiver)
        }
    }

    // Stops the OuisyncService and wait until it's fully stopped. If the service wasn't running,
    // returns immediately.
    private fun stopService() {
        val resultCodeFuture = CompletableFuture<Int>()
        val receiver =
            object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    resultCodeFuture.complete(resultCode)
                }
            }

        context.sendOrderedBroadcast(
            Intent(OuisyncService.ACTION_STOP).setPackage(context.getPackageName()),
            null,
            receiver,
            null,
            0,
            null,
            null,
        )

        assertEquals(resultCodeFuture.get(30, TimeUnit.SECONDS), 1)
    }

    // Execute the given block and wait until notifications of changes in the data of all the
    // cursors are delivered.
    private fun <T> waitForNotification(vararg cursors: Cursor, block: () -> T): T {
        var latch = CountDownLatch(cursors.size)
        val observer =
            object : ContentObserver(Handler(context.mainLooper)) {
                override fun onChange(selfChange: Boolean) {
                    latch.countDown()
                }
            }

        for (cursor in cursors) {
            cursor.registerContentObserver(observer)
        }

        val result = block()

        assertTrue(latch.await(10, TimeUnit.SECONDS))

        return result
    }
}

private fun randomString(size: Int): String {
    val rng = Random.Default
    val alphabet = "abcdefghijklmnopqrstuvwxyz0123456789"
    val builder = StringBuilder(size)

    for (i in 0..<size) {
        builder.append(alphabet[rng.nextInt(alphabet.length)])
    }

    return builder.toString()
}

private fun Cursor.getString(columnName: String): String = getString(getColumnIndexOrThrow(columnName))

private fun Cursor.getInt(columnName: String): Int = getInt(getColumnIndexOrThrow(columnName))

// Simulated remote Ouisync instance
private class RemotePeer(private val tempDir: File, val service: Service, val session: Session) {
    companion object {
        suspend fun create(context: Context): RemotePeer {
            val tempDir = context.getDir(randomString(16), 0)
            val configDir = "${tempDir.path}/config"
            val storeDir = "${tempDir.path}/store"

            val service = Service.start(configDir)

            val session = Session.create(configDir)
            session.setStoreDirs(listOf(storeDir))

            return RemotePeer(tempDir, service, session)
        }
    }

    suspend fun destroy() {
        session.close()
        service.stop()
        tempDir.deleteRecursively()
    }
}

// Shim for InputStream#transferTo
private fun transferTo(src: InputStream, dst: OutputStream): Long {
    val buffer = ByteArray(1024)
    var total = 0L

    while (true) {
        val n = src.read(buffer, 0, buffer.size)
        if (n <= 0) break

        dst.write(buffer, 0, n)
        total += n
    }

    return total
}

// Shim for InputStream#readAllBytes
private fun readAllBytes(src: InputStream): ByteArray = ByteArrayOutputStream().also { transferTo(src, it) }.toByteArray()

// Keep invoking `block` until it succeeds (does not throw) or until the timeout passes. If the
// block succeeds, returns whatever the block returned. If the timeout is reached, throws the last
// exception that the block threw.
@OptIn(kotlin.time.ExperimentalTime::class)
private inline fun <R> repeatUntilSuccess(timeout: Duration = 30.seconds, block: () -> R): R {
    val start = Clock.System.now()

    while (true) {
        try {
            return block()
        } catch (e: Throwable) {
            if (Clock.System.now() - start > timeout) {
                throw e
            } else {
                Thread.sleep(100)
            }
        }
    }
}
