package org.equalitie.ouisync.service

import com.sun.jna.Pointer
import kotlinx.coroutines.suspendCancellableCoroutine
import org.equalitie.ouisync.session.ErrorCode
import org.equalitie.ouisync.session.OuisyncException
import kotlin.coroutines.Continuation
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlin.coroutines.suspendCoroutine

private val bindings = Bindings.INSTANCE

/**
 * Service manages the repositories and runs the sync protocol. It can be interacted with using
 * [Session][org.equalitie.ouisync.session.Session].
 *
 * Note: to create a service, use [Service.start].
 */
class Service private constructor(private var handle: Pointer?) {
    companion object {
        /**
         * Starts the service.
         *
         * @param configPath path to the config directory of this service. If it doesn't exist, it's
         *   created automatically. The service requires both read and write access to it.
         * @param debugLabel Optional label used to distinguish mutliple services running in the same
         *   process. Used mainly for testing and debugging the library itself.
         * @param localEndpoint Optional endpoint the service listens on for local client
         *   connections. Either a unix domain socket (`"unix:///path/to/socket"`, relative paths are
         *   resolved against the config dir) or a TCP endpoint with an auth key
         *   (`"tcp://127.0.0.1:12345?auth_key=<64 hex digits>"`, port 0 picks a random free port).
         *   If `null`, the endpoint from `<configPath>/local_endpoint.conf` is used, or the platform
         *   default if there is none. Either way the actual endpoint is written to
         *   `local_endpoint.conf` so that clients can find it.
         */
        suspend fun start(
            configPath: String,
            debugLabel: String? = null,
            localEndpoint: String? = null,
        ): Service {
            var handle: Pointer? = null

            // Store the handler in a variable to ensure it's not garbage collected prematurely.
            var handler: CoroutineHandler? = null

            try {
                suspendCancellableCoroutine<Unit> { cont ->
                    handler = CoroutineHandler(cont)

                    handle =
                        bindings.start_service(
                            configPath,
                            localEndpoint,
                            debugLabel,
                            handler,
                            null,
                        )

                    cont.invokeOnCancellation { bindings.stop_service(handle, NoopHandler, null) }
                }
            } catch (e: OuisyncException) {
                // The handle must be released even if the service failed to start. The callback is
                // never invoked in that case.
                bindings.stop_service(handle!!, NoopHandler, null)
                throw e
            }

            return Service(handle)
        }
    }

    /** Stops this service. Has no effect if the service has already been stopped. */
    suspend fun stop() {
        val handle = this.handle
        if (handle == null) {
            return
        }

        this.handle = null

        suspendCoroutine<Unit> { cont ->
            handler = CoroutineHandler(cont)
            bindings.stop_service(handle, handler!!, null)
        }

        handler = null
    }

    // Store the handler in a member variable to ensure it's not garbage collected prematurely. Note
    // that storing it in a local variable in the `stop` method was not enough for some reason.
    private var handler: CoroutineHandler? = null
}

private class CoroutineHandler(val cont: Continuation<Unit>) : StatusCallback {
    override fun callback(context: Pointer?, error_code: Short) {
        val errorCode = ErrorCode.fromValue(error_code)

        if (errorCode == ErrorCode.OK) {
            cont.resume(Unit)
        } else {
            cont.resumeWithException(OuisyncException.dispatch(errorCode))
        }
    }
}

private object NoopHandler : StatusCallback {
    override fun callback(context: Pointer?, error_code: Short) = Unit
}

/**
 * Enables logging of Ouisync's internal messages using
 * [Android log API](https://developer.android.com/reference/android/util/Log)
 *
 * Calling this function more than once has no effect. Currently there is no way to disable the
 * logging once it's been enabled.
 */
fun initLog() = bindings.init_log()
