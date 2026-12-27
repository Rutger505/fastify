package com.rutger.fastify.playback

import android.net.Uri
import android.os.Bundle
import androidx.core.net.toUri
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import com.rutger.fastify.core.Origin
import com.rutger.fastify.data.ArtistRef
import com.rutger.fastify.data.Track

const val TRACK_SCHEME = "fastify"

private const val EXTRA_ARTIST_IDS = "fastify.artistIds"
private const val EXTRA_ARTIST_NAMES = "fastify.artistNames"
private const val EXTRA_ALBUM_ID = "fastify.albumId"
private const val EXTRA_AUTOPLAY = "fastify.autoplay"
private const val EXTRA_QUEUED = "fastify.queued"
private const val EXTRA_UID = "fastify.uid"
private const val EXTRA_ADDED_BY = "fastify.addedBy"
private const val EXTRA_QUEUE_META = "fastify.queueMeta"
private const val EXTRA_ROUND = "fastify.round"

/** [MediaItem.addedBy] of tracks queued on this phone (Spotify usernames never contain ':'). */
const val ADDED_BY_YOU = ":you"

/** Queue item id for Spotify Connect (uid): stays the same while items around it move. */
fun newUid(): String = "fy" + java.lang.Long.toHexString(kotlin.random.Random.nextLong())

fun trackUri(id: String): Uri = Uri.Builder().scheme(TRACK_SCHEME).authority("track").appendPath(id).build()

/**
 * `autoplay`: a recommendation appended after the queue ran out (shown under "Recommended").
 * `queued`: added by hand ("Add to queue"): plays before the rest, never shuffled.
 * `addedBy`/`queueMeta`: queued items from Spotify Connect (see [RemoteTrack]); null = queued here.
 * `round`: repeat-context round the item was appended for, 0 = the context as started.
 */
fun Track.toMediaItem(
    autoplay: Boolean = false,
    queued: Boolean = false,
    uid: String = newUid(),
    addedBy: String? = null,
    queueMeta: Map<String, String> = emptyMap(),
    round: Int = 0,
): MediaItem = MediaItem.Builder()
    .setMediaId(id)
    .setUri(trackUri(id))
    .setMediaMetadata(
        MediaMetadata.Builder()
            .setTitle(title)
            .setArtist(artists)
            .setAlbumTitle(album)
            .setArtworkUri(imageUrl?.toUri())
            .setDurationMs(durationMs)
            .setIsPlayable(true)
            .setIsBrowsable(false)
            .setMediaType(MediaMetadata.MEDIA_TYPE_MUSIC)
            // Ids for "Go to artist/album" from the player; extras survive the session IPC.
            .setExtras(
                Bundle().apply {
                    putStringArrayList(EXTRA_ARTIST_IDS, ArrayList(artistRefs.map { it.id }))
                    putStringArrayList(EXTRA_ARTIST_NAMES, ArrayList(artistRefs.map { it.name }))
                    albumId?.let { putString(EXTRA_ALBUM_ID, it) }
                    if (autoplay) putBoolean(EXTRA_AUTOPLAY, true)
                    if (queued) putBoolean(EXTRA_QUEUED, true)
                    putString(EXTRA_UID, uid)
                    if (queued) putString(EXTRA_ADDED_BY, addedBy ?: ADDED_BY_YOU)
                    if (round > 0) putInt(EXTRA_ROUND, round)
                    if (queued && queueMeta.isNotEmpty()) {
                        putBundle(EXTRA_QUEUE_META, Bundle().apply { queueMeta.forEach { (k, v) -> putString(k, v) } })
                    }
                },
            )
            .build(),
    )
    .build()

/** The same item (uid, clip) in another section of the queue. */
fun MediaItem.withOrigin(origin: Origin): MediaItem {
    val extras = Bundle(mediaMetadata.extras ?: Bundle.EMPTY).apply {
        listOf(EXTRA_AUTOPLAY, EXTRA_QUEUED, EXTRA_ADDED_BY, EXTRA_QUEUE_META).forEach(::remove)
        when (origin) {
            Origin.QUEUED -> {
                putBoolean(EXTRA_QUEUED, true)
                putString(EXTRA_ADDED_BY, ADDED_BY_YOU)
                // No longer part of a repeat round: turning repeat off must not drop it.
                remove(EXTRA_ROUND)
            }
            Origin.AUTOPLAY -> putBoolean(EXTRA_AUTOPLAY, true)
            Origin.CONTEXT -> {}
        }
    }
    // MediaMetadata.equals ignores the extras' content: without another difference the player and
    // controllers see an equal timeline and don't report the change.
    return buildUpon().setMediaMetadata(mediaMetadata.buildUpon().setExtras(extras).setCompilation(origin.name).build()).build()
}

fun MediaItem.toTrack(): Track {
    val extras = mediaMetadata.extras
    val ids = extras?.getStringArrayList(EXTRA_ARTIST_IDS).orEmpty()
    val names = extras?.getStringArrayList(EXTRA_ARTIST_NAMES).orEmpty()
    return Track(
        id = mediaId,
        title = mediaMetadata.title?.toString().orEmpty(),
        artists = mediaMetadata.artist?.toString().orEmpty(),
        album = mediaMetadata.albumTitle?.toString().orEmpty(),
        imageUrl = mediaMetadata.artworkUri?.toString(),
        durationMs = mediaMetadata.durationMs ?: 0,
        artistRefs = ids.zip(names) { id, name -> ArtistRef(id, name) },
        albumId = extras?.getString(EXTRA_ALBUM_ID),
    )
}

val MediaItem.isAutoplay: Boolean get() = mediaMetadata.extras?.getBoolean(EXTRA_AUTOPLAY) == true
val MediaItem.isQueued: Boolean get() = mediaMetadata.extras?.getBoolean(EXTRA_QUEUED) == true
/**
 * Queued items: Spotify user who added it in a Jam (username or id), [ADDED_BY_YOU] when queued
 * on this phone, "" when Spotify didn't say. Null for other items and older builds.
 */
val MediaItem.addedBy: String? get() = mediaMetadata.extras?.getString(EXTRA_ADDED_BY)
/** Queued items' Spotify metadata, published back unchanged (see [RemoteTrack.metadata]). */
val MediaItem.queueMeta: Map<String, String> get() {
    val b = mediaMetadata.extras?.getBundle(EXTRA_QUEUE_META) ?: return emptyMap()
    return b.keySet().mapNotNull { k -> b.getString(k)?.let { k to it } }.toMap()
}
val MediaItem.round: Int get() = mediaMetadata.extras?.getInt(EXTRA_ROUND) ?: 0
/** See [newUid]. Items from older builds have none: fall back to the track id. */
val MediaItem.uid: String get() = mediaMetadata.extras?.getString(EXTRA_UID) ?: "fy$mediaId"

/** Controllers strip the URI from media items; rebuild it from the media id. */
fun MediaItem.withPlayableUri(): MediaItem =
    if (localConfiguration != null) this else buildUpon().setUri(trackUri(mediaId)).build()
