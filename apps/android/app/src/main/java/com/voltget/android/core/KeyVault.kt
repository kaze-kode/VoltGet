// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Log
import java.io.File
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * The key the engine seals saved passwords, cookies and tokens with.
 *
 * It is random, made on this device, and on disk only as ciphertext of an Android Keystore key that no program can read
 * and that never leaves the device. The file is excluded from backups (`res/xml/backup_rules.xml`): on another device
 * it would not open.
 */
internal class KeyVault(private val file: File, private val alias: String = "voltget-secrets") {
    constructor(context: Context) : this(File(context.noBackupFilesDir, "secrets.key"))

    /**
     * The key, or `null` when the Keystore cannot be used now. The engine then keeps no secret at all, and a download
     * that needed one asks again: never a weaker copy on disk.
     */
    fun key(): ByteArray? = try {
        read() ?: make()
    } catch (e: Exception) {
        Log.w("VoltGet", "The Keystore gave no key; saved logins are not kept (${e.javaClass.simpleName})")
        null
    }

    private fun read(): ByteArray? {
        val blob = if (file.exists()) file.readBytes() else return null
        val wrapping = keystore().getKey(alias, null) as? SecretKey
        if (wrapping == null || blob.size != IV + KEY + TAG) return lost()
        return try {
            cipher().run {
                init(Cipher.DECRYPT_MODE, wrapping, GCMParameterSpec(TAG * 8, blob, 0, IV))
                doFinal(blob, IV, blob.size - IV)
            }
        } catch (_: javax.crypto.AEADBadTagException) {
            lost()
        } catch (_: android.security.keystore.KeyPermanentlyInvalidatedException) {
            lost()
        }
        // Any other failure may pass (the Keystore service restarting), so the file is left alone.
    }

    /** What was sealed with the old key cannot be opened by anyone any more; a new one is made. */
    private fun lost(): ByteArray? {
        Log.w("VoltGet", "The secrets key no longer opens; saved logins have to be given again")
        file.delete()
        return null
    }

    private fun make(): ByteArray {
        val key = ByteArray(KEY).also { SecureRandom().nextBytes(it) }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, STORE)
        generator.init(
            KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        val cipher = cipher().apply { init(Cipher.ENCRYPT_MODE, generator.generateKey()) }
        val blob = cipher.iv + cipher.doFinal(key)
        // Whole or not at all: half a key is a lost key.
        val temp = File(file.path + ".new")
        temp.outputStream().use { it.write(blob); it.fd.sync() }
        check(temp.renameTo(file)) { "the key could not be saved" }
        return key
    }

    private fun keystore() = KeyStore.getInstance(STORE).apply { load(null) }
    private fun cipher() = Cipher.getInstance("AES/GCM/NoPadding")

    private companion object {
        const val STORE = "AndroidKeyStore"
        const val IV = 12
        const val KEY = 32
        const val TAG = 16
    }
}
