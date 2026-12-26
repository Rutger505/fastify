package com.rutger.fastify.data

import java.io.File
import java.io.IOException

/**
 * Replaces the file in one step; throws when that fails. A tmp name per write: concurrent writers
 * of one file must not share (and rename away) a tmp file.
 */
fun File.writeAtomic(text: String) {
    val tmp = File.createTempFile("$name.", ".tmp", parentFile)
    try {
        tmp.writeText(text)
        if (!tmp.renameTo(this)) throw IOException("renaming ${tmp.name} to $name failed")
    } finally {
        tmp.delete()
    }
}
