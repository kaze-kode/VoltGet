// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.Manifest
import android.app.DownloadManager
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import java.io.File
import java.io.IOException

/**
 * Where finished files go and how they leave the app.
 *
 * Downloads are written straight into the device's Download folder, the part file beside its destination, so a finished
 * file is renamed and never copied. Android 11 and later let an app make and keep its own files there with no
 * permission; Android 8 to 10 ask for the storage permission.
 */
internal object Storage {
    fun defaultFolder(context: Context): File {
        @Suppress("DEPRECATION")
        val shared = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
        // A device with no shared storage ready (rare, or still starting): the app's own folder always is.
        return if (Environment.getExternalStorageState() == Environment.MEDIA_MOUNTED) File(shared, "VoltGet") else File(context.filesDir, "downloads")
    }

    /** The folders a person may choose without any permission, on every Android version VoltGet runs on. */
    @Suppress("DEPRECATION")
    fun choices(): List<File> = listOf(
        File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "VoltGet"),
        Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS),
        File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOCUMENTS), "VoltGet"),
    )

    /**
     * What to ask for before the first download, if this Android needs it. Both, though nothing is read: Android 8 and
     * later grant exactly what is asked for, and shared storage stays closed to an app that may write and not read.
     */
    fun missingPermissions(context: Context): List<String> = listOf(Manifest.permission.READ_EXTERNAL_STORAGE, Manifest.permission.WRITE_EXTERNAL_STORAGE).filter {
        Build.VERSION.SDK_INT < Build.VERSION_CODES.R && context.checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED
    }

    /** `Download/VoltGet`, as a person reads it. */
    fun shown(path: String): String = path.removePrefix(Environment.getExternalStorageDirectory().path).trimStart('/')

    fun mime(name: String): String =
        MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase()) ?: "application/octet-stream"

    /** Let the gallery, the music player and the file manager see a finished file now. */
    fun announce(context: Context, path: String) {
        val file = File(path)
        val files = if (file.isDirectory) file.walk().filter { it.isFile }.take(500).map { it.path }.toList() else listOf(path)
        if (files.isNotEmpty()) MediaScannerConnection.scanFile(context, files.toTypedArray(), null, null)
    }

    /** Only finished downloads are ever shared, and only to the app the person picks. */
    private fun uri(context: Context, file: File): Uri = FileProvider.getUriForFile(context, context.packageName + ".files", file)

    /** An app package is opened by Android's own installer, which asks the person; VoltGet installs nothing. */
    fun opening(context: Context, path: String): Intent? {
        val file = File(path)
        if (!file.isFile) return null
        return Intent(Intent.ACTION_VIEW).setDataAndType(uri(context, file), mime(file.name)).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
    }

    fun open(context: Context, path: String): Boolean {
        val intent = opening(context, path) ?: return false
        return try {
            context.startActivity(intent)
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }

    /** The folder a file is in, in the device's own Files app; where that cannot show one folder, its downloads. */
    fun openFolder(context: Context, path: String): Boolean {
        val folder = shown(path.substringBeforeLast('/'))
        val here = DocumentsContract.buildDocumentUri("com.android.externalstorage.documents", "primary:$folder")
        val ways = listOf(
            Intent(Intent.ACTION_VIEW).setDataAndType(here, DocumentsContract.Document.MIME_TYPE_DIR),
            Intent(DownloadManager.ACTION_VIEW_DOWNLOADS),
        )
        return ways.any { way ->
            try {
                context.startActivity(way.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                true
            } catch (_: ActivityNotFoundException) {
                false
            } catch (_: SecurityException) {
                false
            }
        }
    }

    /** Free and whole room where [folder] is, or `null` when the device does not say. */
    fun room(folder: String): Pair<Long, Long>? {
        // The folder itself may not be there before the first download.
        val there = generateSequence(File(folder)) { it.parentFile }.firstOrNull { it.exists() } ?: return null
        return (there.usableSpace to there.totalSpace).takeIf { it.second > 0 }
    }

    fun sharing(context: Context, vararg paths: String): Intent? {
        val files = paths.map(::File).filter { it.isFile }
        if (files.isEmpty()) return null
        val uris = ArrayList(files.map { uri(context, it) })
        val types = files.map { mime(it.name) }.distinct()
        val send = Intent(if (uris.size == 1) Intent.ACTION_SEND else Intent.ACTION_SEND_MULTIPLE).setType(types.singleOrNull() ?: "*/*").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        if (uris.size == 1) send.putExtra(Intent.EXTRA_STREAM, uris[0]) else send.putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris)
        send.clipData = android.content.ClipData.newRawUri(null, uris[0]).apply { uris.drop(1).forEach { addItem(android.content.ClipData.Item(it)) } }
        return Intent.createChooser(send, null).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
    }

    fun share(context: Context, vararg paths: String) {
        sharing(context, *paths)?.let(context::startActivity)
    }

    /** A list of links the person picked, as text. */
    fun readText(context: Context, from: Uri): String {
        val input = context.contentResolver.openInputStream(from) ?: throw IOException("the file did not open")
        val buffer = ByteArray(MAX_TEXT)
        var n = 0
        input.use { while (n < MAX_TEXT) { val r = it.read(buffer, n, MAX_TEXT - n); if (r < 0) break; n += r } }
        return String(buffer, 0, n, Charsets.UTF_8)
    }

    fun writeText(context: Context, to: Uri, text: String) =
        (context.contentResolver.openOutputStream(to, "wt") ?: throw IOException("the destination did not open")).use { it.write(text.toByteArray()) }

    /** Copy a finished file where the person chose: an SD card, a USB drive, a cloud app. Checked by length. */
    fun copyTo(context: Context, path: String, to: Uri) {
        val from = File(path)
        val written = context.contentResolver.openOutputStream(to, "w")?.use { out -> from.inputStream().use { it.copyTo(out, 1 shl 20) } }
            ?: throw IOException("the destination did not open")
        if (written != from.length()) throw IOException("only $written of ${from.length()} bytes were written")
    }

    /** The same into a folder the person chose, under the file's own name; Android adds a number if that is taken. */
    fun copyInto(context: Context, path: String, folder: Uri) {
        val parent = DocumentsContract.buildDocumentUriUsingTree(folder, DocumentsContract.getTreeDocumentId(folder))
        val to = DocumentsContract.createDocument(context.contentResolver, parent, "application/octet-stream", File(path).name) ?: throw IOException("the destination did not open")
        copyTo(context, path, to)
    }

    /** A `.torrent` another app handed over, read into the app's cache. The engine checks it. */
    fun takeTorrent(context: Context, from: Uri): File = copyTorrent(context, from, File(context.cacheDir, "opened.torrent"))

    /** The bytes of a shared `.torrent`, copied to [out]: the other app's permission to read it ends with the share. */
    fun copyTorrent(context: Context, from: Uri, out: File): File {
        val input = context.contentResolver.openInputStream(from) ?: throw IOException("the file did not open")
        input.use { i ->
            java.io.FileOutputStream(out).use { o ->
                val buffer = ByteArray(64 * 1024)
                var total = 0L
                while (true) {
                    val n = i.read(buffer)
                    if (n < 0) break
                    total += n
                    if (total > MAX_TORRENT) throw IOException("the file is too large to be a torrent")
                    o.write(buffer, 0, n)
                }
                // A share that was accepted is kept: its torrent is on the disk before the share is.
                o.fd.sync()
            }
        }
        return out
    }

    private const val MAX_TEXT = 512 * 1024
    private const val MAX_TORRENT = 32L * 1024 * 1024
}
