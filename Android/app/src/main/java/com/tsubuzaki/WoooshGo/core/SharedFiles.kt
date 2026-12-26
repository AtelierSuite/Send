package com.tsubuzaki.WoooshGo.core

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import java.io.File

/** Copies of picked files. App-private, not cache: the system must not clear it mid-transfer. */
internal fun outboxRoot(context: Context) = File(context.filesDir, "outbox")

/** Files another app shared, waiting for a device to be chosen. */
internal fun shareStagingRoot(context: Context) = File(context.cacheDir, "share_staging")

/** The name comes from another app or device, so it must never act as a path (PROTOCOL.md §5). */
internal fun safeFileName(name: String, fallback: String): String {
    val cleaned = name
        .replace('/', '_')
        .replace('\\', '_')
        .filter { it.code >= 0x20 }
        .trim()
    return cleaned.takeUnless { it.all { c -> c == '.' } } ?: fallback
}

internal fun ContentResolver.displayNameOf(uri: Uri): String {
    val queried = runCatching {
        query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst() && !cursor.isNull(0)) cursor.getString(0) else null
        }
    }.getOrNull()
    val name = queried ?: uri.lastPathSegment?.substringAfterLast('/').orEmpty()
    return safeFileName(name, "shared-file")
}

/** Never overwrites: " (2)", " (3)", ... before the extension. */
internal fun uniqueIn(dir: File, name: String): File {
    var candidate = File(dir, name)
    var counter = 2
    while (candidate.exists()) {
        val dot = name.lastIndexOf('.')
        val base = if (dot > 0) name.substring(0, dot) else name
        val ext = if (dot > 0) name.substring(dot) else ""
        candidate = File(dir, "$base ($counter)$ext")
        counter++
    }
    return candidate
}
