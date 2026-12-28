package com.tsubuzaki.WoooshGo

import android.content.Context
import android.content.res.Configuration
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.Button
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import com.tsubuzaki.WoooshGo.core.CoreEvent
import com.tsubuzaki.WoooshGo.core.FileMeta
import com.tsubuzaki.WoooshGo.core.PeerRef
import com.tsubuzaki.WoooshGo.core.TransferDirection
import com.tsubuzaki.WoooshGo.pairing.PairingManager
import com.tsubuzaki.WoooshGo.peers.DeviceType
import com.tsubuzaki.WoooshGo.peers.Peer
import com.tsubuzaki.WoooshGo.settings.InternetMode
import com.tsubuzaki.WoooshGo.settings.Settings
import com.tsubuzaki.WoooshGo.settings.Visibility
import com.tsubuzaki.WoooshGo.transfer.FileState
import com.tsubuzaki.WoooshGo.transfer.OutgoingOffer
import com.tsubuzaki.WoooshGo.transfer.TransferStatus
import com.tsubuzaki.WoooshGo.transfer.TransferUi
import com.tsubuzaki.WoooshGo.ui.IncomingOfferSheet
import com.tsubuzaki.WoooshGo.ui.MainScreen
import com.tsubuzaki.WoooshGo.ui.PairingScreen
import com.tsubuzaki.WoooshGo.ui.SasSheet
import com.tsubuzaki.WoooshGo.ui.SettingsScreen
import com.tsubuzaki.WoooshGo.ui.theme.WoooshTheme
import java.util.Locale
import kotlinx.coroutines.flow.MutableSharedFlow

class CaptureActivity : ComponentActivity() {
    private companion object {
        var shot = ""
    }

    override fun attachBaseContext(base: Context) {
        val configuration = Configuration(base.resources.configuration).apply {
            setLocale(if (shot.startsWith("ja-")) Locale.JAPAN else Locale.US)
        }
        super.attachBaseContext(base.createConfigurationContext(configuration))
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        check(BuildConfig.DEBUG && packageName == "com.tsubuzaki.AtelierScreenshots.Send")
        enableEdgeToEdge()
        setContent {
            WoooshTheme(darkTheme = false) {
                Surface(Modifier.fillMaxSize()) {
                    if (shot.isEmpty()) {
                        Column(
                            verticalArrangement = Arrangement.Center,
                            horizontalAlignment = Alignment.CenterHorizontally,
                        ) {
                            val scenes = listOf(
                                "01-nearby", "02-review", "03-transfer", "04-code",
                                "05-trusted", "06-outgoing", "07-received", "08-settings",
                            )
                            for (feature in scenes) {
                                Row {
                                    for (language in listOf("en", "ja")) {
                                        val choice = language + "-" + feature
                                        Button(onClick = {
                                            shot = choice
                                            recreate()
                                        }) { Text(choice) }
                                    }
                                }
                            }
                        }
                    } else {
                        SampleScreen(shot.drop(3), shot.startsWith("ja-"))
                    }
                }
            }
        }
    }
}

@Composable
private fun SampleScreen(feature: String, japanese: Boolean) {
    fun text(en: String, ja: String) = if (japanese) ja else en
    val status = remember { MutableSharedFlow<String>() }
    if (feature == "04-code") {
        PairingScreen(
            beginPairingQr = { text("Sample only - school festival photography club", "文化祭実行委員会・写真部のサンプル") },
            onPairWithPayload = {},
            scannerEnabled = false,
            statusMessages = status,
            onBack = {},
        )
        return
    }
    if (feature == "08-settings") {
        SettingsScreen(
            settings = Settings(text("Sensei’s Pixel", "先生のPixel"), Visibility.EVERYONE, InternetMode.OFF, ""),
            deviceIdFormatted = "STUDIO-04",
            fingerprintPhrase = "atlas violet tea mint lamp studio",
            pairedDevices = emptyList(),
            onRevokeDevice = {},
            onDisplayNameChange = {},
            onVisibilityChange = {},
            onInternetModeChange = {},
            onInternetServerUrlChange = {},
            internetError = null,
            onBack = {},
        )
        return
    }
    val examples = listOf(
        text("Arona’s iPhone", "アロナのiPhone") to DeviceType.IPHONE,
        text("Millennium Studio", "ミレニアム映像部") to DeviceType.MAC,
        text("Hifumi’s Tablet", "ヒフミのタブレット") to DeviceType.ANDROID_TABLET,
        text("Abydos Council", "アビドス生徒会") to DeviceType.WINDOWS,
        text("Tea Party", "ティーパーティー") to DeviceType.IPAD,
        text("Yuuka’s Phone", "ユウカのスマホ") to DeviceType.ANDROID_PHONE,
        text("Game Club", "ゲーム開発部") to DeviceType.WINDOWS,
    )
    val peers = examples.mapIndexed { index, (name, type) ->
        val id = "club-" + index
        Peer(id, name, type, 0, discoveredAt = index.toLong(), isStale = false, peerId = id)
    }
    val files = listOf(
        FileMeta(0u, text("School festival.mp4", "文化祭の記録.mp4"), 654_000_000, "video/mp4"),
        FileMeta(1u, text("Club photo.jpg", "部活の集合写真.jpg"), 4_200_000, "image/jpeg"),
        FileMeta(2u, text("Program.pdf", "プログラム.pdf"), 810_000, "application/pdf"),
    )
    val transfer = TransferUi(
        id = "school-festival",
        peerName = peers[1].displayName,
        direction = TransferDirection.SEND,
        files = listOf(FileState(files.first(), bytes = 390_000_000)),
        rate = 12_000_000,
        etaSeconds = 22,
    )
    val received = TransferUi(
        id = "festival-post",
        peerName = peers[3].displayName,
        direction = TransferDirection.RECEIVE,
        files = files.map { FileState(it, bytes = it.size, routed = true) },
        status = TransferStatus.DONE,
        durationMs = 14_000,
    )
    val waiting = OutgoingOffer("festival-print", peers[2].displayName, false, files.size)
    MainScreen(
        peers = peers,
        pairedDeviceIds = setOf("club-0", "club-1", "club-3"),
        visibility = Visibility.EVERYONE,
        transfers = when (feature) {
            "03-transfer" -> listOf(transfer)
            "07-received" -> listOf(received)
            else -> emptyList()
        },
        outgoingOffers = if (feature == "06-outgoing") listOf(waiting) else emptyList(),
        ownFingerprint = "atlas violet tea mint lamp studio",
        stagedShare = null,
        statusMessages = status,
        onSendFiles = { _, _ -> },
        onHoldFiles = {},
        internetEnabled = false,
        onOtherDevice = {},
        onSendStaged = {},
        onSendDirectShare = { _, _ -> },
        onDismissStaged = {},
        onCancelTransfer = {},
        onDismissTransfer = {},
        onRefresh = {},
        onOpenSettings = {},
        onOpenPairing = {},
        onPairPeer = {},
    )
    if (feature == "05-trusted") {
        val tablet = PeerRef("club-2", peers[2].displayName, "", false, deviceType = DeviceType.ANDROID_TABLET)
        SasSheet(PairingManager.SasRequest(tablet, "317028")) {}
    }
    if (feature == "02-review") {
        val sender = PeerRef("club-0", peers[0].displayName, "", true, deviceType = DeviceType.IPHONE)
        IncomingOfferSheet(CoreEvent.IncomingOffer("festival", sender, files), true, {}, {})
    }
}
