package com.voxp2p.app

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.annotation.Keep
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Holds the 256-bit SQLCipher database key. The key is generated once, wrapped with an AES-256-GCM
 * key that never leaves the Android Keystore, and stored as Base64(iv || ciphertext) in private
 * SharedPreferences. The SharedPreferences file is excluded from backups by data_extraction_rules.xml.
 */
@Keep
class SecureKeyStore private constructor(private val context: Context) {
    companion object {
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val WRAP_KEY_ALIAS = "voxp2p_db_wrap_v1"
        private const val PREFS_NAME = "voxp2p_secure_store"
        private const val PREF_WRAPPED_DB_KEY = "db_key_wrapped_v1"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val GCM_IV_BYTES = 12
        private const val GCM_TAG_BITS = 128
        private const val DB_KEY_BYTES = 32

        @JvmStatic
        @Synchronized
        fun loadDatabaseKey(context: Context): ByteArray =
            SecureKeyStore(context.applicationContext).getOrCreateDbKey()
    }

    private fun getOrCreateDbKey(): ByteArray {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val wrapKey = getOrCreateWrapKey()

        val existing = prefs.getString(PREF_WRAPPED_DB_KEY, null)
        if (existing != null) {
            return unwrap(wrapKey, existing)
        }

        val dbKey = ByteArray(DB_KEY_BYTES)
        SecureRandom().nextBytes(dbKey)
        val wrapped = wrap(wrapKey, dbKey)
        check(prefs.edit().putString(PREF_WRAPPED_DB_KEY, wrapped).commit()) {
            "Failed to persist wrapped database key"
        }
        return dbKey
    }

    private fun getOrCreateWrapKey(): SecretKey {
        val keyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        val existing = keyStore.getKey(WRAP_KEY_ALIAS, null) as? SecretKey
        if (existing != null) {
            return existing
        }

        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        generator.init(
            KeyGenParameterSpec.Builder(
                WRAP_KEY_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build()
        )
        return generator.generateKey()
    }

    private fun wrap(wrapKey: SecretKey, plain: ByteArray): String {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, wrapKey)
        val iv = cipher.iv
        check(iv.size == GCM_IV_BYTES) { "Unexpected GCM IV length" }
        val ciphertext = cipher.doFinal(plain)
        return Base64.encodeToString(iv + ciphertext, Base64.NO_WRAP)
    }

    private fun unwrap(wrapKey: SecretKey, encoded: String): ByteArray {
        val data = Base64.decode(encoded, Base64.NO_WRAP)
        require(data.size > GCM_IV_BYTES) { "Wrapped database key is truncated" }
        val iv = data.copyOfRange(0, GCM_IV_BYTES)
        val ciphertext = data.copyOfRange(GCM_IV_BYTES, data.size)
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.DECRYPT_MODE, wrapKey, GCMParameterSpec(GCM_TAG_BITS, iv))
        return cipher.doFinal(ciphertext)
    }
}
