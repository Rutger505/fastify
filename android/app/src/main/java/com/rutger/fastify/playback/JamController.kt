package com.rutger.fastify.playback

import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.JamInfo
import com.rutger.fastify.core.JamJoinOutcome
import com.rutger.fastify.core.JamJoinType
import com.rutger.fastify.core.JamPreview
import com.rutger.fastify.core.LogUploadReason
import com.rutger.fastify.core.NearbyJam
import com.rutger.fastify.core.RemoteCommand
import com.rutger.fastify.core.UserProfile
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.diag.LogUpload
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import android.os.SystemClock
import okhttp3.OkHttpClient
import okhttp3.Request

data class JamUiState(
    val jam: JamInfo? = null,
    /** First read done (null jam = not in one, not "unknown"). */
    val loaded: Boolean = false,
    val busy: Boolean = false,
    val error: String? = null,
    /** Invite being looked at before joining (deep link, share, pasted). */
    val invite: String? = null,
    val preview: JamPreview? = null,
    /** Invite is a nearby Jam (device picker, nudge): joined as discovered_device. */
    val nearby: NearbyJam? = null,
    /** Asked to join a Jam that needs the host's approval: its host, until accepted/rejected. */
    val waitingFor: String? = null,
)

/** Who queued a track in the Jam (queue sheet). */
data class QueueAdder(val name: String, val imageUrl: String?, val isYou: Boolean)

/**
 * Spotify Jam (social-connect) through the native session. Pushes come over the Connect dealer
 * ([FastifyCore.jamWatch]); every push re-reads the Jam.
 *
 * Guest listening on this phone: Spotify transfers the Jam here and relays every change as
 * Connect commands ([ConnectTarget] plays them). Our own skip/seek/queue/play must go to the
 * Jam instead ([redirect]), else the phone drifts away from it. Pause stays local, like Spotify.
 */
class JamController(private val scope: CoroutineScope, private val core: () -> FastifyCore, private val http: () -> OkHttpClient) {
    private val _state = MutableStateFlow(JamUiState())
    val state: StateFlow<JamUiState> = _state

    private val _sheet = MutableStateFlow(false)
    /** Jam sheet shown (opened from the player, a deep link or a share). */
    val sheet: StateFlow<Boolean> = _sheet

    private val _notices = MutableSharedFlow<String>(extraBufferCapacity = 4, onBufferOverflow = BufferOverflow.DROP_OLDEST)
    /** One-off messages (removed by the host, Jam ended) for a toast. */
    val notices: SharedFlow<String> = _notices

    private val generation = AtomicLong()
    private var watcher: Job? = null
    /** Last start/join from this app + when (elapsedRealtime): attributes the Jam the next push shows. */
    @Volatile private var localAction: Pair<String, Long>? = null
    /** Jam Spotify told us is over; sessions/current can keep answering it for a while after. */
    @Volatile private var endedId: String? = null

    private val _profiles = MutableStateFlow<Map<String, UserProfile>>(emptyMap())
    /** Public profiles of queue adders who aren't Jam members (left, or named by user id). */
    val profiles: StateFlow<Map<String, UserProfile>> = _profiles
    private val profileLookups = ConcurrentHashMap.newKeySet<String>()

    /**
     * [addedBy] (MediaItem.addedBy / RemoteTrack.addedBy) as a person: [ADDED_BY_YOU], a Jam
     * member (username or id), else a fetched profile. Null = not known (yet): call [lookupProfile].
     */
    fun adder(addedBy: String, jam: JamInfo, profiles: Map<String, UserProfile>): QueueAdder? {
        if (addedBy == ADDED_BY_YOU) return QueueAdder("you", null, isYou = true)
        if (addedBy.isEmpty()) return null
        jam.members.firstOrNull { it.username.equals(addedBy, ignoreCase = true) || it.id == addedBy }?.let { m ->
            return QueueAdder(if (m.isCurrentUser) "you" else m.name, m.imageUrl.ifEmpty { null }, m.isCurrentUser)
        }
        val p = profiles[addedBy] ?: return null
        return QueueAdder(p.displayName.ifEmpty { addedBy }, p.imageUrl, isYou = false)
    }

    /** Fetch [username]'s profile once per process; a failure caches the bare username. */
    fun lookupProfile(username: String) {
        if (username.isEmpty() || username == ADDED_BY_YOU || !profileLookups.add(username)) return
        scope.launch(Dispatchers.IO) {
            val profile = try {
                core().userProfile(username).also { AppLog.d(TAG, "queue adder $username: profile \"${it.displayName}\"") }
            } catch (e: CancellationException) {
                profileLookups.remove(username)
                throw e
            } catch (e: Exception) {
                AppLog.w(TAG, "queue adder $username: profile failed, showing the username", e)
                UserProfile(username, "", null)
            }
            _profiles.value = _profiles.value + (username to profile)
        }
    }

    /** Session to redirect player commands to: guest playing the Jam on this phone. */
    val guestSessionId: String?
        get() = _state.value.jam?.takeIf { !it.isHost && it.listeningHere }?.sessionId

    fun openSheet() { _sheet.value = true; refresh("Jam sheet opened") }
    fun closeSheet() { _sheet.value = false; _state.value = _state.value.copy(invite = null, preview = null, nearby = null, error = null) }

    /** Watch pushes for the app's lifetime: the service needs the Jam state in the background too. */
    @Synchronized
    fun startWatching() {
        if (watcher?.isActive == true) return
        watcher = scope.launch(Dispatchers.IO) {
            refresh("app start")
            var version = 0uL
            var failures = 0
            var idlePolls = 0
            while (isActive) {
                runCatching { core().jamWatch(version) }
                    .onSuccess { e ->
                        failures = 0
                        if (e.version != version) {
                            version = e.version
                            idlePolls = 0
                            AppLog.i(TAG, "push ${e.reason}")
                            notice(e.reason)?.let { _notices.tryEmit(it) }
                            if (e.reason in ENDED) ended(e.reason)
                            refresh("push ${e.reason}")
                        } else if (_state.value.jam != null && ++idlePolls >= RECHECK_POLLS) {
                            // A push missed during a dealer reconnect would leave a dead Jam showing forever.
                            idlePolls = 0
                            AppLog.d(TAG, "no push for a while, re-reading the Jam")
                            refresh("periodic re-read")
                        }
                    }
                    .onFailure { e ->
                        if (e is CancellationException) throw e
                        AppLog.w(TAG, "watch failed", e, repeated = true)
                        if (failures == 0) LogUpload.trigger(LogUploadReason.JAM)
                        delay(2_000L shl failures.coerceAtMost(4))
                        failures++
                    }
            }
        }
    }

    private fun notice(reason: String): String? = when (reason) {
        "YOU_WERE_KICKED" -> "The host removed you from the Jam"
        "SESSION_DELETED" -> if (_state.value.jam?.isHost == false) "The host ended the Jam" else null
        else -> null
    }

    /** Drop the Jam right away on an end push instead of trusting the next sessions/current. */
    private fun ended(reason: String) {
        val was = _state.value.jam ?: return
        endedId = was.sessionId
        generation.incrementAndGet() // a request in flight may still answer with the old Jam
        AppLog.i(TAG, "left Jam ${was.sessionId} (push $reason)")
        _state.value = JamUiState(loaded = true)
    }

    /** Re-read the Jam; [cause] (push reason, sheet opened, ...) names who changed it in the log. */
    fun refresh(cause: String = "re-read") = run("refresh", quiet = true, cause = cause) { core().jamGet() }

    fun start(source: String) {
        AppLog.i(TAG, "starting a Jam ($source)")
        localAction = "started here ($source)" to SystemClock.elapsedRealtime()
        run("start Jam", cause = "started here ($source)") { core().jamStart().also { endedId = null } }
    }

    /** Show [invite] (link, spotify:socialsession:, token) with who's in it, before joining. */
    fun openInvite(invite: String) {
        _sheet.value = true
        _state.value = _state.value.copy(invite = invite, preview = null, error = null)
        val request = generation.incrementAndGet()
        scope.launch(Dispatchers.IO) {
            val r = runCatching { core().jamPreview(resolveInvite(invite)) }
            if (request != generation.get()) return@launch
            r.onSuccess {
                AppLog.i(TAG, "invite preview (${inviteKind(invite)}): ${it.members.size} members")
                _state.value = _state.value.copy(preview = it)
            }
                .onFailure { e ->
                    if (e is CancellationException) throw e
                    AppLog.w(TAG, "invite preview failed (${inviteKind(invite)})", e)
                    _state.value = _state.value.copy(error = describe(e))
                }
        }
    }

    /** Confirm joining a Jam found nearby (device picker, nudge) in the sheet. */
    fun openNearby(nearby: NearbyJam) {
        generation.incrementAndGet() // a preview still loading mustn't replace it
        _sheet.value = true
        _state.value = _state.value.copy(invite = nearby.joinToken, preview = null, nearby = nearby, error = null)
        AppLog.i(TAG, "nearby Jam opened: ${nearby.hostName}'s on \"${nearby.deviceName}\"")
    }

    /** Join a nearby Jam; one that needs the host's approval sends a join request and waits. */
    fun joinNearby(nearby: NearbyJam, listenHere: Boolean) {
        localAction = "joined here (UI: nearby Jam)" to SystemClock.elapsedRealtime()
        val request = generation.incrementAndGet()
        _state.value = _state.value.copy(busy = true, error = null)
        scope.launch(Dispatchers.IO) {
            val r = runCatching { core().jamJoinAs(nearby.joinToken, listenHere, JamJoinType.DISCOVERED_DEVICE, nearby.needsHostApproval) }
            if (request != generation.get()) return@launch
            r.onSuccess { outcome ->
                when (outcome) {
                    is JamJoinOutcome.Joined -> {
                        endedId = null
                        val jam = outcome.jam
                        AppLog.i(TAG, "in Jam ${jam.sessionId} (join nearby): host ${jam.hostName} on ${jam.hostDeviceName}, " +
                            "${if (jam.listeningHere) "listening here" else "controlling"}, ${jam.members.size} members")
                        _state.value = JamUiState(jam = jam, loaded = true)
                    }
                    JamJoinOutcome.WaitingForApproval -> {
                        AppLog.i(TAG, "join request sent to ${nearby.hostName}, waiting for approval")
                        _state.value = _state.value.copy(busy = false, waitingFor = nearby.hostName.ifBlank { "the host" })
                        waitForApproval()
                    }
                }
            }.onFailure { e ->
                if (e is CancellationException) throw e
                AppLog.w(TAG, "join nearby Jam failed", e)
                LogUpload.trigger(LogUploadReason.JAM)
                _state.value = _state.value.copy(busy = false, error = "join Jam: ${describe(e)}")
            }
        }
    }

    private var approvalPoll: Job? = null

    /**
     * Until the host answers: re-check every [APPROVAL_POLL_MS] (join request pushes wake it
     * sooner, [approvalUpdate]); accepted -> the session shows up, rejected -> waiting is over.
     */
    @Synchronized
    private fun waitForApproval() {
        approvalPoll?.cancel()
        approvalPoll = scope.launch(Dispatchers.IO) {
            val until = System.currentTimeMillis() + APPROVAL_TIMEOUT_MS
            while (isActive && _state.value.waitingFor != null) {
                if (System.currentTimeMillis() > until) {
                    AppLog.i(TAG, "no answer to the join request in ${APPROVAL_TIMEOUT_MS / 60_000} min, stopped waiting")
                    _state.value = _state.value.copy(waitingFor = null, error = "The host didn't answer the join request")
                    break
                }
                delay(APPROVAL_POLL_MS)
                checkApproval()
            }
        }
    }

    /** Join request push (social watch): check now whether we're waiting. */
    fun approvalUpdate(status: String) {
        if (_state.value.waitingFor == null) return
        AppLog.d(TAG, "join request update ($status) while waiting: checking")
        scope.launch(Dispatchers.IO) { checkApproval() }
    }

    private suspend fun checkApproval() {
        val host = _state.value.waitingFor ?: return
        val status = try {
            core().jamStatus("")
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            return AppLog.w(TAG, "join approval check failed", e, repeated = true)
        }
        when {
            status.session != null -> {
                AppLog.i(TAG, "join request accepted by $host")
                _state.value = _state.value.copy(waitingFor = null)
                refresh("join request accepted")
            }
            !status.waitingForApproval -> {
                AppLog.i(TAG, "join request to $host no longer pending (rejected or cancelled)")
                _state.value = _state.value.copy(waitingFor = null, error = "$host didn't accept the join request")
                _notices.tryEmit("$host didn't let you join the Jam")
            }
            else -> AppLog.d(TAG, "join request to $host still pending")
        }
    }

    /** Stop waiting here (the request stays with the host until it expires). */
    fun stopWaiting() {
        if (_state.value.waitingFor == null) return
        AppLog.i(TAG, "stopped waiting for join approval (user)")
        approvalPoll?.cancel()
        _state.value = _state.value.copy(waitingFor = null)
    }

    /** Errors from outside the controller (QR scanner) shown in the sheet. */
    fun showError(message: String) { _state.value = _state.value.copy(error = message) }

    fun join(invite: String, listenHere: Boolean) = run("join Jam", cause = "joined here (UI: invite, ${inviteKind(invite)})".also {
        localAction = it to SystemClock.elapsedRealtime()
    }) {
        core().jamJoin(resolveInvite(invite), listenHere).also { endedId = null } // rejoining after a kick is allowed
    }

    fun leave(source: String) {
        val jam = _state.value.jam ?: return
        AppLog.i(TAG, "${if (jam.isHost) "ending" else "leaving"} Jam ${jam.sessionId} ($source)")
        run("leave Jam", cause = source) { core().jamLeave(jam.sessionId); null }
    }

    fun setQueueOnly(enabled: Boolean) {
        val jam = _state.value.jam ?: return AppLog.i(TAG, "queue-only ${if (enabled) "on" else "off"}: no Jam, ignored")
        AppLog.i(TAG, "queue-only ${if (enabled) "on" else "off"} for Jam ${jam.sessionId} (UI: Jam sheet)")
        run("change Jam permissions") {
            core().jamSetQueueOnly(jam.sessionId, enabled)
            core().jamGet()
        }
    }

    fun kick(memberId: String, source: String) {
        val jam = _state.value.jam ?: return
        AppLog.i(TAG, "removing ${jam.members.find { it.id == memberId }?.name ?: memberId} from Jam ${jam.sessionId} ($source)")
        run("remove Jam member", cause = "removed here ($source)") {
            core().jamKick(jam.sessionId, memberId)
            core().jamGet()
        }
    }

    /** Send [cmd] to the Jam when we're a guest playing it here. False: not in that mode. */
    fun redirect(cmd: RemoteCommand): Boolean {
        val id = guestSessionId ?: return false
        scope.launch(Dispatchers.IO) {
            runCatching { core().jamCommand(id, cmd) }.onFailure { e ->
                if (e is CancellationException) throw e
                AppLog.w(TAG, "command $cmd failed", e)
                LogUpload.trigger(LogUploadReason.JAM)
                _notices.tryEmit("Jam: ${describe(e)}")
            }
        }
        return true
    }

    /** Invite form for logs, never the token. */
    private fun inviteKind(invite: String): String = when {
        Regex("""spotify(\.app)?\.link/""").containsMatchIn(invite) -> "short link"
        "open.spotify.com" in invite -> "open.spotify.com link"
        "spotify:socialsession:" in invite -> "spotify: uri"
        else -> "other text"
    }

    /** spotify.link short links redirect (sometimes in script) to open.spotify.com/socialsession/<token>. */
    private fun resolveInvite(invite: String): String {
        val text = invite.trim()
        val short = Regex("""https?://spotify(\.app)?\.link/\S+""").find(text)?.value
        if (short == null) {
            // Shared text can wrap the link in a sentence.
            return Regex("""https://open\.spotify\.com/\S*socialsession/[A-Za-z0-9_-]+""").find(text)?.value
                ?: Regex("""spotify:socialsession:[A-Za-z0-9_-]+""").find(text)?.value
                ?: text
        }
        http().newCall(Request.Builder().url(short).get().build()).execute().use { response ->
            val landed = response.request.url.toString()
            TOKEN.find(landed)?.let { return "https://open.spotify.com/socialsession/${it.groupValues[1]}" }
            val body = response.body.string()
            val token = TOKEN.find(body)?.groupValues?.get(1)
                ?: error("${response.code}: link is not a Spotify Jam invite (landed on ${response.request.url.host}${response.request.url.encodedPath.take(40)})")
            return "https://open.spotify.com/socialsession/$token"
        }
    }

    private fun run(label: String, quiet: Boolean = false, cause: String = label, action: suspend () -> JamInfo?) {
        val request = generation.incrementAndGet()
        if (!quiet) _state.value = _state.value.copy(busy = true, error = null)
        scope.launch(Dispatchers.IO) {
            val result = runCatching { action() }
            if (request != generation.get()) return@launch
            result.onSuccess { reported ->
                val jam = reported?.takeUnless { it.sessionId == endedId }
                if (reported != null && jam == null) AppLog.d(TAG, "$label: ignoring ended Jam ${reported.sessionId} still reported by Spotify")
                logChange(_state.value.jam, jam, label, cause)
                // A finished join/start replaces the invite view with the Jam; a pending join request survives a refresh.
                _state.value = JamUiState(jam = jam, loaded = true, waitingFor = if (jam == null) _state.value.waitingFor else null)
            }.onFailure { e ->
                if (e is CancellationException) throw e
                AppLog.w(TAG, "$label failed", e, repeated = quiet)
                if (!quiet) LogUpload.trigger(LogUploadReason.JAM)
                _state.value = _state.value.copy(busy = false, loaded = true, error = if (quiet && !_sheet.value) null else "$label: ${describe(e)}")
            }
        }
    }

    /**
     * Who started/changed the Jam: started/joined here (with the UI source) vs seen through a push
     * or re-read (Spotify, a Chromecast or another app started it: host + device from the session),
     * session id changes, members joining/leaving, the Jam moving to another device.
     */
    private fun logChange(was: JamInfo?, jam: JamInfo?, label: String, cause: String) {
        fun where(j: JamInfo) = "host ${j.hostName.ifBlank { "?" }} on ${j.hostDeviceName.ifBlank { "?" }}" +
            "${if (j.hostDeviceId.isNotBlank()) " (${j.hostDeviceId})" else ""}, ${if (j.isHost) "we host" else "guest"}, " +
            "${if (j.listeningHere) "listening here" else "controlling"}, ${j.members.size} members"
        // A push re-read can overtake our own start/join answer: still ours then.
        val recent = localAction?.takeIf { SystemClock.elapsedRealtime() - it.second < LOCAL_ACTION_MS }?.first
        val here = label != "refresh" || recent != null
        val cause = if (label == "refresh" && recent != null) "$recent, seen via $cause" else cause
        when {
            was == null && jam == null -> return
            jam == null -> AppLog.i(TAG, "left Jam ${was?.sessionId} ($cause)")
            was == null -> AppLog.i(TAG, "in Jam ${jam.sessionId} (${if (here) cause else "seen via $cause, not started or joined from this app"}): ${where(jam)}")
            was.sessionId != jam.sessionId -> AppLog.i(TAG, "Jam session ${was.sessionId} -> ${jam.sessionId} " +
                "(${if (here) cause else "seen via $cause, not started or joined from this app"}): ${where(jam)}")
            else -> {
                if (was.hostDeviceId != jam.hostDeviceId || was.hostDeviceName != jam.hostDeviceName) {
                    AppLog.i(TAG, "Jam ${jam.sessionId} now plays on ${jam.hostDeviceName.ifBlank { "?" }} (${jam.hostDeviceId}), " +
                        "was ${was.hostDeviceName.ifBlank { "?" }} (${was.hostDeviceId}) ($cause)")
                }
                val before = was.members.associateBy { it.id }
                val after = jam.members.associateBy { it.id }
                for ((id, m) in after) if (id !in before) {
                    AppLog.i(TAG, "Jam member joined: ${m.name} (${if (m.isListening) "listening" else "controlling"}${if (m.isHost) ", host" else ""}) ($cause)")
                }
                for ((id, m) in before) if (id !in after) {
                    val removed = "KICKED" in cause || cause.startsWith("removed here")
                    AppLog.i(TAG, "Jam member ${if (removed) "removed" else "left"}: ${m.name} ($cause)")
                }
            }
        }
    }

    private fun describe(e: Throwable) = "${e.javaClass.simpleName}: ${e.message}"

    private companion object {
        const val TAG = "Jam"
        val ENDED = setOf("SESSION_DELETED", "YOU_WERE_KICKED")
        /** A Jam showing up this soon after our start/join is ours. */
        const val LOCAL_ACTION_MS = 20_000L
        /** Idle watch polls (~25 s each) before re-reading a Jam we're in. */
        const val RECHECK_POLLS = 2
        const val APPROVAL_POLL_MS = 5_000L
        const val APPROVAL_TIMEOUT_MS = 5 * 60_000L
        val TOKEN = Regex("""socialsession(?:/|:|%2F|%3A)([A-Za-z0-9_-]{8,64})""", RegexOption.IGNORE_CASE)
    }
}
