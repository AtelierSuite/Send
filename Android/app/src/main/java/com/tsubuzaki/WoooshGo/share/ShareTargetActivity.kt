package com.tsubuzaki.WoooshGo.share

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.util.Log
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.core.content.IntentCompat
import androidx.lifecycle.lifecycleScope
import com.tsubuzaki.WoooshGo.MainActivity
import com.tsubuzaki.WoooshGo.R
import com.tsubuzaki.WoooshGo.core.displayNameOf
import com.tsubuzaki.WoooshGo.core.shareStagingRoot
import com.tsubuzaki.WoooshGo.core.uniqueIn
import com.tsubuzaki.WoooshGo.WoooshApplication
import com.tsubuzaki.WoooshGo.ui.theme.WoooshTheme
import java.io.File
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Items are copied into cacheDir because share-sheet URI grants do not reliably outlive
 * this activity (DESIGN.md §8). A Direct Share shortcut carries its target device along.
 */
class ShareTargetActivity : ComponentActivity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            WoooshTheme {
                Surface(modifier = Modifier.fillMaxSize()) {
                    Column(
                        modifier = Modifier
                            .fillMaxSize()
                            .padding(32.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.Center,
                    ) {
                        CircularProgressIndicator()
                        Spacer(Modifier.height(16.dp))
                        Text(
                            stringResource(R.string.share_preparing),
                            style = MaterialTheme.typography.bodyLarge,
                        )
                    }
                }
            }
        }

        val app = application as WoooshApplication
        lifecycleScope.launch {
            val shared = extractUris(intent)
            val staged = withContext(Dispatchers.IO) { stageAll(shared) }
            if (staged.isEmpty()) {
                Toast.makeText(
                    this@ShareTargetActivity,
                    getString(R.string.share_nothing),
                    Toast.LENGTH_SHORT,
                ).show()
                finish()
                return@launch
            }

            if (staged.size < shared.size) {
                Toast.makeText(
                    this@ShareTargetActivity,
                    getString(R.string.error_files_skipped),
                    Toast.LENGTH_LONG,
                ).show()
            }

            val shortcutId = intent.getStringExtra(Intent.EXTRA_SHORTCUT_ID)
            val targetDevice = shortcutId
                ?.let(ShortcutPublisher::deviceIdFromShortcut)
                ?.let { deviceId ->
                    app.trustStore.refreshNow().firstOrNull { it.deviceId == deviceId }
                }

            app.outbox.arm(
                OutboxRepository.StagedShare(
                    uris = staged,
                    targetDeviceId = targetDevice?.deviceId,
                    targetDisplayName = targetDevice?.displayName,
                )
            )
            startActivity(
                Intent(this@ShareTargetActivity, MainActivity::class.java)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            )
            finish()
        }
    }

    private fun extractUris(intent: Intent): List<Uri> {
        val uris = when (intent.action) {
            Intent.ACTION_SEND ->
                listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))

            Intent.ACTION_SEND_MULTIPLE ->
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)
                    ?.filterNotNull()
                    .orEmpty()

            else -> emptyList()
        }
        if (uris.isNotEmpty()) return uris
        // ClipData fallback (some apps only populate clipData).
        val clip = intent.clipData ?: return emptyList()
        return (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
    }

    private fun stageAll(uris: List<Uri>): List<Uri> {
        val stagingRoot = File(shareStagingRoot(this), UUID.randomUUID().toString()).apply { mkdirs() }
        val staged = uris.mapNotNull { uri ->
            runCatching {
                val target = uniqueIn(stagingRoot, contentResolver.displayNameOf(uri))
                contentResolver.openInputStream(uri)?.use { input ->
                    target.outputStream().use { input.copyTo(it) }
                } ?: return@runCatching null
                Uri.fromFile(target)
            }.getOrElse {
                Log.w("WoooshShare", "could not stage $uri", it)
                null
            }
        }
        if (staged.isNotEmpty()) return staged

        // Text-only share (EXTRA_TEXT, no stream) → stage as a .txt file.
        val text = intent.getStringExtra(Intent.EXTRA_TEXT) ?: return emptyList()
        val target = uniqueIn(stagingRoot, "Shared text.txt")
        target.writeText(text)
        return listOf(Uri.fromFile(target))
    }
}
