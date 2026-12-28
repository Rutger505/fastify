package com.rutger.fastify

import android.app.Application
import android.content.Context
import coil3.ImageLoader
import coil3.PlatformContext
import coil3.SingletonImageLoader
import coil3.disk.DiskCache
import coil3.memory.MemoryCache
import com.rutger.fastify.data.CacheDirs
import okio.Path.Companion.toOkioPath

class FastifyApp : Application(), SingletonImageLoader.Factory {
    lateinit var container: AppContainer
        private set

    override fun onCreate() {
        super.onCreate()
        com.rutger.fastify.diag.AppLog.init(this)
        com.rutger.fastify.diag.LogUpload.init(this) { container.http }
        container = AppContainer(this)
        container.warmUp()
        container.updater.start()
    }

    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        val rt = Runtime.getRuntime()
        com.rutger.fastify.diag.AppLog.i("App", "trim memory level $level, heap ${(rt.totalMemory() - rt.freeMemory()) / 1_048_576} of ${rt.maxMemory() / 1_048_576} MB")
    }

    // Artwork is cache-first too: 256 MB on disk (not cacheDir, see CacheDirs), so covers render without network on launch.
    override fun newImageLoader(context: PlatformContext): ImageLoader =
        ImageLoader.Builder(context)
            .memoryCache { MemoryCache.Builder().maxSizePercent(context, 0.2).build() }
            .diskCache {
                DiskCache.Builder()
                    .directory(CacheDirs.images(context).toOkioPath())
                    .maxSizeBytes(256L * 1024 * 1024)
                    .build()
            }
            .build()
}

val Context.container: AppContainer
    get() = (applicationContext as FastifyApp).container
