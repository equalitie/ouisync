package org.equalitie.ouisync.android

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import org.junit.Assert.assertEquals
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.random.Random

// Starts the OuisyncService and waits until it's started. `configure` can be used to add extras to
// the start intent.
internal fun startOuisyncService(
    context: Context,
    configure: Intent.() -> Unit = {},
) {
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
        context.startService(Intent(context, OuisyncService::class.java).apply(configure))
        latch.await(30, TimeUnit.SECONDS)
    } finally {
        context.unregisterReceiver(receiver)
    }
}

// Stops the OuisyncService and wait until it's fully stopped. If the service wasn't running,
// returns immediately.
internal fun stopOuisyncService(context: Context) {
    assertEquals(sendOrderedBroadcastAndWait(context, OuisyncService.ACTION_STOP), 1)
}

// Checks whether the OuisyncService is running.
internal fun isOuisyncServiceRunning(context: Context): Boolean = sendOrderedBroadcastAndWait(context, OuisyncService.ACTION_STATUS) == 1

// Sends an ordered broadcast with the given action to the package of `context` and returns its
// result code.
private fun sendOrderedBroadcastAndWait(context: Context, action: String): Int {
    val resultCodeFuture = CompletableFuture<Int>()
    val receiver =
        object : BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                resultCodeFuture.complete(resultCode)
            }
        }

    context.sendOrderedBroadcast(
        Intent(action).setPackage(context.getPackageName()),
        null,
        receiver,
        null,
        0,
        null,
        null,
    )

    return resultCodeFuture.get(30, TimeUnit.SECONDS)
}

internal fun randomString(size: Int): String {
    val rng = Random.Default
    val alphabet = "abcdefghijklmnopqrstuvwxyz0123456789"
    val builder = StringBuilder(size)

    for (i in 0..<size) {
        builder.append(alphabet[rng.nextInt(alphabet.length)])
    }

    return builder.toString()
}
