package com.rutger.fastify.auth

import android.content.Context
import android.net.Uri
import android.util.Base64
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.diag.NetworkLog
import java.io.BufferedReader
import java.io.IOException
import java.io.InputStreamReader
import java.net.InetAddress
import java.net.ServerSocket
import java.net.SocketTimeoutException
import java.security.MessageDigest
import java.security.SecureRandom
import kotlin.time.Duration
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds
import kotlin.time.TimeSource
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import okhttp3.FormBody
import okhttp3.OkHttpClient
import okhttp3.Request

/**
 * OAuth (authorization code + PKCE) with Spotify's desktop client id, the same flow librespot uses.
 * No developer app needed. The redirect lands on a loopback HTTP server inside the app.
 *
 * The access token is only used for the first librespot login (never for the Web API, which
 * 429s for this client id); librespot then stores reusable credentials so later launches skip
 * OAuth entirely.
 *
 * The redirect arrives while the Custom Tab is on top, and a backgrounded app can't reach the
 * network (Doze / data saver block it), so the token request waits for [foreground] and [network]
 * and retries network errors.
 */
class AuthManager(
    context: Context,
    private val http: () -> OkHttpClient,
    private val core: () -> FastifyCore,
    /** MainActivity is started (visible). */
    private val foreground: StateFlow<Boolean>,
    private val network: StateFlow<NetworkLog.State?>,
) {
    private val prefs = context.getSharedPreferences("auth", Context.MODE_PRIVATE)
    private val json = Json { ignoreUnknownKeys = true }

    private val _loggedIn = MutableStateFlow(prefs.getString(KEY_REFRESH, null) != null)
    val loggedIn: StateFlow<Boolean> = _loggedIn
    val isLoggedIn: Boolean get() = _loggedIn.value


    /** Runs the whole login. [openBrowser] must show the URL (Custom Tab). */
    suspend fun login(openBrowser: suspend (Uri) -> Unit) = withContext(Dispatchers.IO) {
        val verifier = randomToken(64)
        val challenge = base64Url(MessageDigest.getInstance("SHA-256").digest(verifier.toByteArray()))
        val state = randomToken(16)
        val url = Uri.parse(AUTHORIZE_URL).buildUpon()
            .appendQueryParameter("client_id", CLIENT_ID)
            .appendQueryParameter("response_type", "code")
            .appendQueryParameter("redirect_uri", REDIRECT_URI)
            .appendQueryParameter("code_challenge_method", "S256")
            .appendQueryParameter("code_challenge", challenge)
            .appendQueryParameter("state", state)
            .appendQueryParameter("scope", SCOPES.joinToString(" "))
            .build()

        val code = ServerSocket(REDIRECT_PORT, 4, InetAddress.getByName("127.0.0.1")).use { server ->
            server.soTimeout = 5 * 60 * 1000
            withContext(Dispatchers.Main) { openBrowser(url) }
            awaitCode(server, state)
        }
        AppLog.i("Auth", "OAuth redirect received (foreground=${foreground.value}, network=${network.value})")
        awaitForegroundAndNetwork()
        val tokens = requestTokenWithRetry(
            FormBody.Builder()
                .add("grant_type", "authorization_code")
                .add("code", code)
                .add("redirect_uri", REDIRECT_URI)
                .add("client_id", CLIENT_ID)
                .add("code_verifier", verifier)
                .build(),
        )
        val refresh = tokens.refreshToken ?: error("Spotify returned no refresh token")
        store(tokens.accessToken, tokens.expiresIn, refresh)
        AppLog.i("Auth", "OAuth ok, scopes granted: ${tokens.scope}")
        core().login(tokens.accessToken)
        AppLog.i("Auth", "librespot login ok")
        _loggedIn.value = true
    }

    fun logout() {
        prefs.edit().clear().apply()
        runCatching { core().logout() }
        _loggedIn.value = false
    }

    private fun store(access: String, expiresIn: Long, refresh: String) {
        prefs.edit()
            .putString(KEY_ACCESS, access)
            .putLong(KEY_EXPIRES, System.currentTimeMillis() + expiresIn * 1000)
            .putString(KEY_REFRESH, refresh)
            .apply()
    }

    private fun networkUsable(): Boolean = network.value?.available == true

    private suspend fun awaitNetwork(timeout: Duration): Boolean =
        withTimeoutOrNull(timeout) { network.first { it?.available == true } } != null

    /**
     * The redirect page links (and auto-navigates) to fastify://auth, which brings MainActivity
     * back; Android unblocks the network once we're visible. Bounded: the code expires, so on
     * timeout the request is tried anyway and fails with a real error.
     */
    private suspend fun awaitForegroundAndNetwork() {
        if (foreground.value && networkUsable()) return
        AppLog.d("Auth", "waiting for foreground + network before the token request")
        val started = TimeSource.Monotonic.markNow()
        val ready = withTimeoutOrNull(READY_TIMEOUT) {
            combine(foreground, network) { fg, net -> fg && net?.available == true }.first { it }
        }
        if (ready == null) {
            AppLog.w(
                "Auth",
                "not foreground + online after $READY_TIMEOUT (foreground=${foreground.value}, " +
                    "network=${network.value}); requesting token anyway",
            )
        } else {
            AppLog.d("Auth", "foreground + network after ${started.elapsedNow().inWholeMilliseconds} ms")
        }
    }

    /**
     * Retries network errors ([IOException]: DNS, connect, timeouts) with backoff, waiting for
     * the network in between. HTTP errors ([TokenEndpointException], e.g. invalid_grant) and bad
     * responses fail right away. The last error is rethrown unchanged so the UI shows it.
     */
    private suspend fun requestTokenWithRetry(body: FormBody): TokenResponse {
        val started = TimeSource.Monotonic.markNow()
        var backoff = RETRY_BACKOFF
        var attempt = 1
        while (true) {
            AppLog.d("Auth", "token request attempt $attempt/$TOKEN_ATTEMPTS (network=${network.value})")
            try {
                val tokens = requestToken(body)
                AppLog.i("Auth", "token request ok (attempt $attempt/$TOKEN_ATTEMPTS)")
                return tokens
            } catch (e: IOException) {
                val elapsed = started.elapsedNow()
                if (attempt >= TOKEN_ATTEMPTS || elapsed >= TOKEN_DEADLINE) {
                    AppLog.w(
                        "Auth",
                        "token request failed after $attempt attempt(s), ${elapsed.inWholeSeconds} s: " +
                            "${e.javaClass.simpleName}: ${e.message}",
                        e,
                    )
                    throw e
                }
                AppLog.d("Auth", "token request attempt $attempt failed: ${e.javaClass.simpleName}: ${e.message}; retry in $backoff")
                delay(backoff)
                if (!networkUsable()) {
                    val online = awaitNetwork((TOKEN_DEADLINE - started.elapsedNow()).coerceAtLeast(Duration.ZERO))
                    AppLog.d("Auth", "network before retry: ${if (online) "up" else "still down, trying anyway"}")
                }
                backoff *= 2
                attempt++
            } catch (e: TokenEndpointException) {
                AppLog.w("Auth", "token request failed (attempt $attempt/$TOKEN_ATTEMPTS): ${e.message}")
                throw e
            }
        }
    }

    private fun requestToken(body: FormBody): TokenResponse {
        val request = Request.Builder().url(TOKEN_URL).post(body).build()
        http().newCall(request).execute().use { resp ->
            val text = resp.body.string()
            if (!resp.isSuccessful) throw TokenEndpointException(resp.code, text)
            return json.decodeFromString(TokenResponse.serializer(), text)
        }
    }

    /** Non-2xx from the token endpoint; [body] is Spotify's error JSON (no tokens). */
    class TokenEndpointException(val code: Int, val body: String) : Exception("token endpoint $code: ${body.take(200).replace('\n', ' ')}")

    /** Accept loopback connections until the /login redirect arrives. */
    private fun awaitCode(server: ServerSocket, expectedState: String): String {
        while (true) {
            val socket = try {
                server.accept()
            } catch (e: SocketTimeoutException) {
                error("Login timed out")
            }
            socket.use { s ->
                val line = BufferedReader(InputStreamReader(s.getInputStream())).readLine().orEmpty()
                val path = line.split(" ").getOrNull(1).orEmpty()
                val uri = Uri.parse("http://127.0.0.1$path")
                if (uri.path != "/login") {
                    s.getOutputStream().write("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".toByteArray())
                    return@use
                }
                val ok = uri.getQueryParameter("state") == expectedState && uri.getQueryParameter("code") != null
                val body = if (ok) SUCCESS_HTML else FAILURE_HTML
                val bytes = body.toByteArray()
                s.getOutputStream().write(
                    ("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n" +
                        "Content-Length: ${bytes.size}\r\nConnection: close\r\n\r\n").toByteArray() + bytes,
                )
                s.getOutputStream().flush()
                if (!ok) error(uri.getQueryParameter("error") ?: "Login was not completed")
                return uri.getQueryParameter("code")!!
            }
        }
    }

    @Serializable
    private data class TokenResponse(
        @SerialName("access_token") val accessToken: String,
        @SerialName("expires_in") val expiresIn: Long,
        @SerialName("refresh_token") val refreshToken: String? = null,
        val scope: String? = null,
    )

    companion object {
        /** Spotify desktop client (librespot's KEYMASTER_CLIENT_ID). */
        const val CLIENT_ID = "65b708073fc0480ea92a077233ca87bd"
        private const val REDIRECT_PORT = 8898
        private const val REDIRECT_URI = "http://127.0.0.1:8898/login"
        private const val AUTHORIZE_URL = "https://accounts.spotify.com/authorize"
        private const val TOKEN_URL = "https://accounts.spotify.com/api/token"
        /** Wait for foreground + network after the redirect; well within the code's lifetime. */
        private val READY_TIMEOUT = 5.minutes
        private const val TOKEN_ATTEMPTS = 4
        private val RETRY_BACKOFF = 1.seconds
        /** No new attempt after this (each attempt is also capped by OkHttp's 30 s call timeout). */
        private val TOKEN_DEADLINE = 60.seconds
        val SCOPES = listOf(
            "streaming",
            "user-read-private",
            "user-read-email",
            "playlist-read-private",
            "playlist-read-collaborative",
            "user-library-read",
            "user-library-modify",
            "user-read-recently-played",
            "user-top-read",
            "user-follow-read",
        )
        private const val KEY_ACCESS = "access"
        private const val KEY_EXPIRES = "expires"
        private const val KEY_REFRESH = "refresh"

        private val SUCCESS_HTML = """
            <!doctype html><html><head><meta name="viewport" content="width=device-width">
            <meta http-equiv="refresh" content="0;url=fastify://auth"></head>
            <body style="background:#121212;color:#fff;font-family:sans-serif;text-align:center;padding-top:30vh">
            <h2>Approved ⚡</h2><p>Return to Fastify to finish logging in.</p>
            <p><a style="color:#1ed760" href="fastify://auth">Back to Fastify</a></p>
            </body></html>
        """.trimIndent()
        private val FAILURE_HTML = """
            <!doctype html><html><body style="background:#121212;color:#fff;font-family:sans-serif;text-align:center;padding-top:30vh">
            <h2>Login failed</h2><p><a style="color:#1ed760" href="fastify://auth">Back to Fastify</a></p></body></html>
        """.trimIndent()

        private fun randomToken(bytes: Int): String =
            base64Url(ByteArray(bytes).also { SecureRandom().nextBytes(it) })

        private fun base64Url(data: ByteArray): String =
            Base64.encodeToString(data, Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP)
    }
}
