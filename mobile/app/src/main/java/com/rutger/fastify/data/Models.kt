package com.rutger.fastify.data

import com.rutger.fastify.core.PlayedKey
import com.rutger.fastify.core.LibraryPlaylists
import com.rutger.fastify.core.mergeRecentlyPlayed
import com.rutger.fastify.core.LyricsSource
import com.rutger.fastify.core.LyricsSync
import kotlinx.serialization.Serializable

// ---- App models (what the UI and caches use) ----

@Serializable
data class ArtistRef(val id: String, val name: String)

/** Artist with a picture: search results, "Fans also like". */
@Serializable
data class ArtistItem(val id: String, val name: String, val imageUrl: String? = null)

@Serializable
data class Track(
    val id: String,
    val title: String,
    val artists: String,
    val album: String,
    val imageUrl: String?,
    val durationMs: Long,
    /** Artists with ids, for "Go to artist". Empty in snapshots written before this existed. */
    val artistRefs: List<ArtistRef> = emptyList(),
    val albumId: String? = null,
) {
    fun albumCollection(): Collection? = albumId?.let {
        Collection(CollectionKind.ALBUM, it, album, artists, imageUrl)
    }
}

@Serializable
enum class CollectionKind {
    LIKED, PLAYLIST, ALBUM,

    /** Liked Songs filtered to one artist (id = artist id): derived from the Liked snapshot, never stored. */
    ARTIST_LIKED,
}

@Serializable
data class Collection(
    val kind: CollectionKind,
    val id: String,
    val title: String,
    val subtitle: String,
    val imageUrl: String?,
    /** Playlist owner's username, to know which playlists can be edited. */
    val owner: String? = null,
    /** Playlist owner's display name (profile nickname), shown in the opened playlist. */
    val ownerName: String? = null,
    /** Who made it, for sorting by creator: playlist owner's name, album artists. */
    val creator: String? = null,
) {
    val cacheKey: String get() = "${kind.name.lowercase()}_$id"

    /**
     * Playlist whose owner's display name isn't known: none, or the username itself (profile lookup
     * failed; older snapshots stored the username as name). A display name equal to the username
     * also counts: re-asking is cheap (the core caches names per process).
     */
    val ownerNameMissing: Boolean
        get() = kind == CollectionKind.PLAYLIST && !owner.isNullOrEmpty() && (ownerName.isNullOrEmpty() || ownerName == owner)

    /** With the owner's display [name], also where the username stood in for it (subtitle parts, creator). */
    fun withOwnerName(name: String): Collection {
        val user = owner ?: return this
        fun swap(part: String) = when (part) {
            user -> name
            "By $user" -> "By $name"
            else -> part
        }
        return copy(
            ownerName = name,
            creator = if (creator == null || creator == user) name else creator,
            subtitle = subtitle.split(" · ").joinToString(" · ") { p -> p.split(" • ").joinToString(" • ", transform = ::swap) },
        )
    }

    /** [withOwnerName] when the name is missing and [names] knows the owner. */
    fun withOwnerNames(names: Map<String, String>): Collection =
        if (ownerNameMissing) owner?.let(names::get)?.let(::withOwnerName) ?: this else this

    /** Spotify context uri (seeds autoplay). Liked Songs needs the username. */
    fun contextUri(username: String?): String? = when (kind) {
        CollectionKind.PLAYLIST -> "spotify:playlist:$id"
        CollectionKind.ALBUM -> "spotify:album:$id"
        CollectionKind.LIKED -> username?.let { "spotify:user:$it:collection" }
        // Spotify's own context for an artist's liked songs; autoplay accepts it.
        CollectionKind.ARTIST_LIKED -> username?.let { "spotify:user:$it:collection:artist:$id" }
    }

    companion object {
        val Liked = Collection(CollectionKind.LIKED, "liked", "Liked Songs", "Your favourites", null)

        fun artistLiked(artistId: String, artistName: String) =
            Collection(CollectionKind.ARTIST_LIKED, artistId, "Liked Songs", artistName, null)

        /** Artist id in an artist's liked songs context uri (`spotify:user:<u>:collection:artist:<id>`). */
        fun artistLikedId(contextUri: String): String? =
            contextUri.takeIf { it.startsWith("spotify:user:") }?.substringAfter(":collection:artist:", "")?.takeIf { it.isNotEmpty() }
    }
}

/** Library + home sections. Recently played tracks are live from [PlayHistory], not in here. */
@Serializable
data class HomeData(
    /** Rootlist playlists. */
    val playlists: List<Collection> = emptyList(),
    /** Saved albums. */
    val albums: List<Collection> = emptyList(),
    /** Spotify's personal playlists (On Repeat, Wrapped "Your Top Songs <year>", mixes); not in the rootlist. */
    val madeForYou: List<Collection> = emptyList(),
    /**
     * Playlists/albums played on any device (Spotify's recently-played), newest first. Library ones
     * plus the most recent others (headers fetched), see [LibraryRepository].
     */
    val played: List<PlayedCollection> = emptyList(),
    /** Last recently-played fetch failed (then [played] is the cached list); not stored. */
    @kotlinx.serialization.Transient val playedError: String? = null,
) {
    /** Every playlist/album this knows the header of (library first). */
    fun allCollections(): List<Collection> = playlists + madeForYou + albums + played.map { it.collection }

    /** Every collection with [Collection.withOwnerNames] applied. */
    fun withOwnerNames(names: Map<String, String>): HomeData = if (names.isEmpty()) this else copy(
        playlists = playlists.map { it.withOwnerNames(names) },
        madeForYou = madeForYou.map { it.withOwnerNames(names) },
        played = played.map { it.copy(collection = it.collection.withOwnerNames(names)) },
    )
}

/** A playlist/album with when it was last played (unix ms). */
@Serializable
data class PlayedCollection(val collection: Collection, val playedAt: Long)

/**
 * Spotify's recently played ([HomeData.played]) merged with Fastify's own ([ContextHistory]), by
 * collection, latest play wins; newest first. Without the playlists [username] deleted.
 */
fun mergePlayed(home: HomeData?, local: List<PlayedCollection>, username: String?): List<PlayedCollection> {
    val remote = home?.played.orEmpty()
    fun keys(list: List<PlayedCollection>) = list.map { PlayedKey(it.collection.cacheKey, it.playedAt, it.collection.owner) }
    val library = if (home != null && username != null) LibraryPlaylists(username, home.playlists.map { it.cacheKey }) else null
    return mergeRecentlyPlayed(keys(remote), keys(local), library).map { m ->
        PlayedCollection((if (m.remote) remote else local)[m.index.toInt()].collection, m.playedAt)
    }
}

@Serializable
data class SearchResults(
    val tracks: List<Track> = emptyList(),
    val albums: List<Collection> = emptyList(),
    val playlists: List<Collection> = emptyList(),
    val artists: List<ArtistItem> = emptyList(),
)

@Serializable
data class ArtistPageData(
    val id: String,
    val name: String,
    val imageUrl: String?,
    val biography: String?,
    val topTracks: List<Track>,
    val albums: List<Collection>,
    val singles: List<Collection>,
    val compilations: List<Collection>,
    val appearsOn: List<Collection>,
    /** Total streams per top track id; empty when Spotify didn't provide them. */
    val playcounts: Map<String, Long> = emptyMap(),
    /** "Fans also like"; empty in snapshots written before this existed. */
    val related: List<ArtistItem> = emptyList(),
    /** Followed when fetched; null in snapshots written before this existed (unknown). */
    val followed: Boolean? = null,
    /** "About" stats; null/empty when Spotify didn't provide them or in older snapshots. */
    val monthlyListeners: Long? = null,
    val followers: Long? = null,
    val topCities: List<ArtistCityItem> = emptyList(),
    /** Wide header banner; null when Spotify has none or in older snapshots (header uses imageUrl). */
    val headerImageUrl: String? = null,
    /** Photo gallery for "About"; empty when Spotify has none or in older snapshots. */
    val gallery: List<String> = emptyList(),
)

/** One "Where people listen" row on the artist page. */
@Serializable
data class ArtistCityItem(val city: String, val country: String, val listeners: Long)

/** Album details the track list doesn't carry: who made it and when. */
@Serializable
data class AlbumHeader(
    val id: String,
    val artists: List<ArtistRef>,
    val year: Int?,
    val type: String,
)

/** One word (Spotify: syllable); a line's words concatenated give its text, trailing spaces included. */
data class LyricWordData(val text: String, val startMs: Long, val endMs: Long)

/** [endMs] null when the provider has none; [wordTimings] empty unless [LyricsData.sync] is Word. */
data class LyricLineData(
    val startMs: Long,
    val words: String,
    val endMs: Long? = null,
    val wordTimings: List<LyricWordData> = emptyList(),
)

/** [synced]: line starts are meaningful (sync Line or Word). [provider]: display name. */
data class LyricsData(
    val synced: Boolean,
    val lines: List<LyricLineData>,
    val provider: String,
    val sync: LyricsSync = if (synced) LyricsSync.LINE else LyricsSync.UNSYNCED,
    val source: LyricsSource = LyricsSource.SPOTIFY,
)

/** Cache-first value: [data] can be stale while [refreshing]. */
data class Loadable<T>(val data: T?, val refreshing: Boolean, val error: String? = null)
