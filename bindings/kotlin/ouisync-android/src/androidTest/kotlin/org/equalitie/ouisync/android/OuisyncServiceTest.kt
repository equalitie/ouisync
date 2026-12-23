package org.equalitie.ouisync.android

import android.Manifest
import android.content.Context
import android.os.ParcelFileDescriptor
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.filters.SdkSuppress
import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.runBlocking
import org.equalitie.ouisync.service.initLog
import org.junit.After
import org.junit.Assert.assertFalse
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import kotlin.time.Duration.Companion.seconds

@RunWith(AndroidJUnit4::class)
class OuisyncServiceTest {
    companion object {
        // Shortened timeout of `dataSync` foreground services (normally 6 hours).
        private val FGS_TIMEOUT = 5.seconds
    }

    private lateinit var context: Context
    private lateinit var tempDir: File

    @Before
    fun setUp() {
        context = InstrumentationRegistry.getInstrumentation().targetContext
        tempDir = context.getDir(randomString(16), 0)

        runBlocking { context.setConfigPath("${tempDir.path}/config") }

        initLog()
    }

    @After
    fun tearDown() {
        if (isOuisyncServiceRunning(context)) {
            stopOuisyncService(context)
        }

        shell("device_config delete activity_manager data_sync_fgs_timeout_duration")
        shell("device_config set_sync_disabled_for_tests none")

        tempDir.deleteRecursively()
    }

    // Since Android 15, `dataSync` foreground services (which is what keeps Ouisync syncing while
    // the app is not visible) may run in the background for at most 6 hours in any 24 hour period.
    // The budget resets whenever the user brings the app to the foreground. When it runs out, the
    // system calls `onTimeout` and the service then has a few seconds to stop itself. If it
    // doesn't, the system crashes the app, taking the in-process Ouisync service down with it.
    //
    // Stopping cleanly on timeout means the service gets its full 6 hours of background sync
    // instead of ending in a crash, and leaves the app in a state from which syncing can be resumed
    // later (e.g. when the user opens the app again, or by a scheduled job).
    //
    // See https://developer.android.com/develop/background-work/services/fgs/timeout
    @SdkSuppress(minSdkVersion = 35)
    @Test
    fun testForegroundServiceTimeout() {
        // Shorten the timeout. The `data_sync_fgs_timeout_duration` setting is documented in the
        // "Testing" section of the page linked above. `set_sync_disabled_for_tests` prevents the
        // system from overwriting the setting while the test runs. It's not documented on the web
        // apart from the commit that introduced it
        // (https://android.googlesource.com/platform/frameworks/base/+/ad3d45a642e30bc5b653a0ee46a95348aa870a4f),
        // but `adb shell device_config help` describes it.
        shell("device_config set_sync_disabled_for_tests until_reboot")
        shell(
            "device_config put activity_manager data_sync_fgs_timeout_duration " +
                "${FGS_TIMEOUT.inWholeMilliseconds}",
        )

        // The notification title makes the service go foreground. Starting a foreground service
        // while the app is in the background (which the test app always is, as it has no visible
        // activity) is not normally allowed, so temporarily borrow the permission from the shell.
        val uiAutomation = InstrumentationRegistry.getInstrumentation().uiAutomation
        uiAutomation.adoptShellPermissionIdentity(
            Manifest.permission.START_FOREGROUND_SERVICES_FROM_BACKGROUND,
        )

        try {
            startOuisyncService(context) {
                putExtra(OuisyncService.EXTRA_NOTIFICATION_CONTENT_TITLE, "test")
            }
        } finally {
            uiAutomation.dropShellPermissionIdentity()
        }

        // On timeout the service must stop itself. If it doesn't, the system crashes the app (and
        // thus this test) shortly after.
        Thread.sleep((FGS_TIMEOUT + 5.seconds).inWholeMilliseconds)

        assertFalse(isOuisyncServiceRunning(context))
    }
}

// Runs the given shell command and waits for it to finish. Returns its output.
private fun shell(command: String): String {
    val output =
        InstrumentationRegistry.getInstrumentation().uiAutomation.executeShellCommand(command)
    return ParcelFileDescriptor.AutoCloseInputStream(output).use { it.readBytes().decodeToString() }
}
