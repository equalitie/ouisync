package org.equalitie.ouisync.dart.example

import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.util.Log
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel

class MainActivity : FlutterActivity() {
    companion object {
        private val CHANNEL = "org.equalitie.ouisync.dart.example/native"
        private val TAG = "ouisync-example"
    }

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)

        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, CHANNEL).setMethodCallHandler { call, result ->
            when (call.method) {
                "viewFile" -> {
                    val uri = Uri.parse(call.arguments as String)
                    result.success(viewFile(uri))
                }
                "shareFile" -> {
                    val uri = Uri.parse(call.arguments as String)
                    result.success(shareFile(uri))
                }
                else -> {
                    result.notImplemented()
                }
            }
        }
    }

    private fun viewFile(uri: Uri): Boolean {
        val mimeType = contentResolver.getType(uri) ?: "application/octet-stream"
        val intent =
            Intent(Intent.ACTION_VIEW)
                // Some apps (e.g., Google Files) can't open the file unless we specify the type
                // explicitly.
                .setDataAndType(uri, mimeType)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)

        try {
            startActivity(intent)
        } catch (e: ActivityNotFoundException) {
            Log.d(TAG, "no default app found for $uri")
            return false
        } catch (e: Exception) {
            Log.e(TAG, "failed to start activity", e)
            throw e
        }

        return true
    }

    private fun shareFile(uri: Uri): Boolean {
        val intent =
            Intent(Intent.ACTION_SEND)
                .setType("*/*")
                .putExtra(Intent.EXTRA_STREAM, uri)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)

        try {
            startActivity(Intent.createChooser(intent, null))
        } catch (e: ActivityNotFoundException) {
            Log.d(TAG, "no app found for $uri")
            return false
        }

        return true
    }
}
