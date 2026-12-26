package com.tsubuzaki.WoooshGo.ui

import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.InsertDriveFile
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.Link
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.PhotoLibrary
import androidx.compose.material.icons.outlined.Public
import androidx.compose.material.icons.outlined.QrCode2
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material.icons.outlined.WifiTethering
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.tsubuzaki.WoooshGo.R
import com.tsubuzaki.WoooshGo.core.TransferId
import com.tsubuzaki.WoooshGo.core.relayLimitText
import com.tsubuzaki.WoooshGo.peers.Peer
import com.tsubuzaki.WoooshGo.settings.Visibility
import com.tsubuzaki.WoooshGo.share.OutboxRepository
import com.tsubuzaki.WoooshGo.transfer.OutgoingOffer
import com.tsubuzaki.WoooshGo.transfer.TransferUi
import kotlinx.coroutines.flow.SharedFlow

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MainScreen(
    peers: List<Peer>,
    /** Never match on display name: a shared name would fake a "Paired" badge (PROTOCOL.md §3.1). */
    pairedDeviceIds: Set<String>,
    visibility: Visibility?,
    transfers: List<TransferUi>,
    outgoingOffers: List<OutgoingOffer>,
    /** Straight from `core.fingerprintPhrase()`; the shell never derives it. */
    ownFingerprint: String?,
    stagedShare: OutboxRepository.StagedShare?,
    statusMessages: SharedFlow<String>,
    onSendFiles: (Peer, List<Uri>) -> Unit,
    /** Files picked for a device that has left the list: kept until another is tapped. */
    onHoldFiles: (List<Uri>) -> Unit,
    internetEnabled: Boolean,
    onOtherDevice: () -> Unit,
    onSendStaged: (Peer) -> Unit,
    onSendDirectShare: (Peer, String) -> Unit,
    onDismissStaged: () -> Unit,
    onCancelTransfer: (TransferId) -> Unit,
    onDismissTransfer: (TransferId) -> Unit,
    onRefresh: () -> Unit,
    onOpenSettings: () -> Unit,
    onOpenPairing: () -> Unit,
    onPairPeer: (Peer) -> Unit,
) {
    val snackbarHostState = remember { SnackbarHostState() }
    LaunchedEffect(Unit) {
        statusMessages.collect { snackbarHostState.showSnackbar(it) }
    }

    var pickerPeer by remember { mutableStateOf<Peer?>(null) }

    // Survives the activity being reclaimed while the picker is in front.
    var launchTargetRid by rememberSaveable { mutableStateOf<String?>(null) }
    val onPicked = { uris: List<Uri> ->
        val peer = peers.firstOrNull { it.rid == launchTargetRid }
        launchTargetRid = null
        if (uris.isNotEmpty()) {
            if (peer != null) onSendFiles(peer, uris) else onHoldFiles(uris)
        }
    }

    val mediaPicker = rememberLauncherForActivityResult(
        ActivityResultContracts.PickMultipleVisualMedia(),
        onPicked,
    )
    val documentPicker = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments(),
        onPicked,
    )

    // A fresh row has no DeviceID, and its name proves nothing: it only picks which row to
    // dial, and the dial is pinned to the chosen device's key. Two matches wait for a tap.
    LaunchedEffect(stagedShare, peers) {
        val share = stagedShare ?: return@LaunchedEffect
        val alive = peers.filterNot { it.isStale }
        val deviceId = share.targetDeviceId ?: return@LaunchedEffect
        val target = alive.firstOrNull { it.peerId == deviceId }
            ?: alive.singleOrNull {
                it.peerId == null && it.address != null && it.displayName == share.targetDisplayName
            }
        target?.let { onSendDirectShare(it, deviceId) }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(stringResource(R.string.app_name)) },
                actions = {
                    IconButton(onClick = onOpenPairing) {
                        Icon(
                            Icons.Outlined.QrCode2,
                            contentDescription = stringResource(R.string.action_pair_device),
                        )
                    }
                    IconButton(onClick = onRefresh) {
                        Icon(
                            Icons.Outlined.Refresh,
                            contentDescription = stringResource(R.string.action_refresh),
                        )
                    }
                    IconButton(onClick = onOpenSettings) {
                        Icon(
                            Icons.Outlined.Settings,
                            contentDescription = stringResource(R.string.action_settings),
                        )
                    }
                },
            )
        },
        snackbarHost = { SnackbarHost(snackbarHostState) },
    ) { padding ->
        if (peers.isEmpty() && transfers.isEmpty() && outgoingOffers.isEmpty() && stagedShare == null) {
            EmptyState(
                visibility = visibility,
                onOpenPairing = onOpenPairing,
                internetEnabled = internetEnabled,
                onOtherDevice = onOtherDevice,
                modifier = Modifier
                    .fillMaxSize()
                    .padding(padding),
            )
        } else {
            // Registry order is append-only by first sighting: never re-sort (DESIGN.md §5).
            LazyColumn(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(padding),
            ) {
                if (stagedShare != null) {
                    item(key = "staged-share") {
                        StagedShareBanner(
                            share = stagedShare,
                            onDismiss = onDismissStaged,
                        )
                    }
                }
                // An unpaired send must show our fingerprint opposite the receiver's sheet.
                items(outgoingOffers, key = { "offer-${it.transferId}" }) { offer ->
                    OutgoingOfferCard(
                        offer = offer,
                        ownFingerprint = ownFingerprint,
                        onCancel = { onCancelTransfer(offer.transferId) },
                    )
                }
                items(transfers, key = { "transfer-${it.id}" }) { transfer ->
                    TransferCard(
                        transfer = transfer,
                        onCancel = { onCancelTransfer(transfer.id) },
                        onDismiss = { onDismissTransfer(transfer.id) },
                    )
                }
                // Pinned FIRST: appended, every new discovery would push it down (DESIGN.md §5).
                if (internetEnabled) {
                    item(key = "other-device") {
                        OtherDeviceRow(onOtherDevice)
                    }
                    item(key = "other-device-divider") {
                        HorizontalDivider(Modifier.padding(vertical = 8.dp))
                    }
                }
                items(peers, key = { it.rid }) { peer ->
                    PeerRow(
                        peer = peer,
                        // A ticket row is never paired, whatever the trust store says.
                        isPaired = !peer.viaTicket &&
                            peer.peerId != null && peer.peerId in pairedDeviceIds,
                        armedToSend = stagedShare != null,
                        onClick = {
                            if (stagedShare != null) {
                                onSendStaged(peer)
                            } else {
                                pickerPeer = peer
                            }
                        },
                        onSendFiles = { pickerPeer = peer },
                        onPair = { onPairPeer(peer) },
                        onShowMyCode = onOpenPairing,
                    )
                }
            }
        }
    }

    pickerPeer?.let { peer ->
        AlertDialog(
            onDismissRequest = { pickerPeer = null },
            title = { Text(stringResource(R.string.transfer_send_to_title, peer.displayName)) },
            text = {
                Column {
                    PickerOption(
                        icon = Icons.Outlined.PhotoLibrary,
                        label = stringResource(R.string.action_photos_and_videos),
                        onClick = {
                            pickerPeer = null
                            launchTargetRid = peer.rid
                            mediaPicker.launch(
                                PickVisualMediaRequest(
                                    ActivityResultContracts.PickVisualMedia.ImageAndVideo
                                )
                            )
                        },
                    )
                    PickerOption(
                        icon = Icons.AutoMirrored.Outlined.InsertDriveFile,
                        label = stringResource(R.string.action_files),
                        onClick = {
                            pickerPeer = null
                            launchTargetRid = peer.rid
                            documentPicker.launch(arrayOf("*/*"))
                        },
                    )
                }
            },
            confirmButton = {},
            dismissButton = {
                TextButton(onClick = { pickerPeer = null }) {
                    Text(stringResource(R.string.action_cancel))
                }
            },
        )
    }
}

@Composable
private fun PickerOption(icon: ImageVector, label: String, onClick: () -> Unit) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(vertical = 12.dp),
    ) {
        Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.primary)
        Spacer(Modifier.width(16.dp))
        Text(label, style = MaterialTheme.typography.bodyLarge)
    }
}

@Composable
private fun StagedShareBanner(
    share: OutboxRepository.StagedShare,
    onDismiss: () -> Unit,
) {
    Card(
        colors = CardDefaults.cardColors(
            containerColor = MaterialTheme.colorScheme.primaryContainer,
        ),
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 6.dp),
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            modifier = Modifier.padding(start = 16.dp, top = 8.dp, bottom = 8.dp, end = 4.dp),
        ) {
            Icon(
                Icons.AutoMirrored.Outlined.Send,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.onPrimaryContainer,
            )
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f)) {
                Text(
                    text = pluralStringResource(
                        R.plurals.share_batch_ready, share.uris.size, share.uris.size,
                    ),
                    style = MaterialTheme.typography.titleSmall,
                    color = MaterialTheme.colorScheme.onPrimaryContainer,
                )
                Text(
                    text = share.targetDisplayName
                        ?.let { stringResource(R.string.share_batch_waiting, it) }
                        ?: stringResource(R.string.share_batch_tap_hint),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onPrimaryContainer,
                )
            }
            IconButton(onClick = onDismiss) {
                Icon(
                    Icons.Outlined.Close,
                    contentDescription = stringResource(R.string.action_discard_shared),
                    tint = MaterialTheme.colorScheme.onPrimaryContainer,
                )
            }
        }
    }
}

@Composable
private fun OtherDeviceRow(onClick: () -> Unit) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 12.dp)
            .heightIn(min = 48.dp),
    ) {
        Icon(
            Icons.Outlined.Public,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.primary,
            modifier = Modifier.size(32.dp),
        )
        Spacer(Modifier.width(16.dp))
        Column {
            Text(
                text = stringResource(R.string.other_device_title),
                style = MaterialTheme.typography.bodyLarge,
            )
            Text(
                text = stringResource(R.string.other_device_subtitle),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun PeerRow(
    peer: Peer,
    isPaired: Boolean,
    armedToSend: Boolean,
    onClick: () -> Unit,
    onSendFiles: () -> Unit,
    onPair: () -> Unit,
    onShowMyCode: () -> Unit,
) {
    var menuOpen by remember { mutableStateOf(false) }
    // The same actions as the Apple context menu; long press is Android's equivalent.
    Box {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            modifier = Modifier
                .fillMaxWidth()
                // Stale rows stay in place: grayed out and not clickable, never removed.
                .alpha(if (peer.isStale) 0.38f else 1f)
                .combinedClickable(
                    enabled = !peer.isStale,
                    onLongClickLabel = stringResource(R.string.action_device_options),
                    onLongClick = { menuOpen = true },
                    onClick = onClick,
                )
                .padding(horizontal = 16.dp, vertical = 12.dp),
        ) {
            Icon(
                imageVector = peer.deviceType.icon(),
                contentDescription = peer.deviceType.label(),
                modifier = Modifier.size(28.dp),
                tint = MaterialTheme.colorScheme.primary,
            )
            Spacer(Modifier.width(16.dp))
            Column(Modifier.weight(1f)) {
                Text(
                    text = peer.displayName,
                    style = MaterialTheme.typography.bodyLarge,
                )
                Text(
                        text = when {
                        peer.isStale -> stringResource(R.string.peer_state_away)
                        armedToSend -> stringResource(R.string.peer_state_tap_to_send)
                        peer.isRelayed -> stringResource(
                            R.string.peer_state_ready_internet_limited,
                            relayLimitText(LocalContext.current),
                        )
                        // Said plainly: the row is otherwise indistinguishable from a LAN device.
                        peer.viaTicket -> stringResource(R.string.peer_state_ready_internet)
                        isPaired -> stringResource(R.string.peer_state_ready_paired)
                        else -> stringResource(R.string.peer_state_ready)
                    },
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (isPaired) {
                // Checkmark on the row, never a separate section (DESIGN.md §5).
                Icon(
                    Icons.Outlined.CheckCircle,
                    contentDescription = stringResource(R.string.peer_badge_paired),
                    modifier = Modifier.size(20.dp),
                    tint = MaterialTheme.colorScheme.primary,
                )
            }
        }
        DropdownMenu(expanded = menuOpen, onDismissRequest = { menuOpen = false }) {
            DropdownMenuItem(
                text = { Text(stringResource(R.string.action_send_files)) },
                leadingIcon = { Icon(Icons.AutoMirrored.Outlined.Send, contentDescription = null) },
                onClick = {
                    menuOpen = false
                    onSendFiles()
                },
            )
            if (!isPaired) {
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.action_pair_this_device)) },
                    leadingIcon = { Icon(Icons.Outlined.Link, contentDescription = null) },
                    onClick = {
                        menuOpen = false
                        onPair()
                    },
                )
            }
            DropdownMenuItem(
                text = { Text(stringResource(R.string.action_show_my_code)) },
                leadingIcon = { Icon(Icons.Outlined.QrCode2, contentDescription = null) },
                onClick = {
                    menuOpen = false
                    onShowMyCode()
                },
            )
        }
    }
}

@Composable
private fun EmptyState(
    visibility: Visibility?,
    onOpenPairing: () -> Unit,
    internetEnabled: Boolean,
    onOtherDevice: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Box(modifier = modifier.padding(32.dp), contentAlignment = Alignment.Center) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            Icon(
                imageVector = Icons.Outlined.WifiTethering,
                contentDescription = null,
                modifier = Modifier.size(56.dp),
                tint = MaterialTheme.colorScheme.primary,
            )
            Spacer(Modifier.height(16.dp))
            Text(
                text = stringResource(R.string.empty_title),
                style = MaterialTheme.typography.titleMedium,
                textAlign = TextAlign.Center,
            )
            Spacer(Modifier.height(8.dp))
            Text(
                text = stringResource(R.string.empty_body),
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
            Spacer(Modifier.height(8.dp))
            Text(
                text = when (visibility) {
                    Visibility.EVERYONE -> stringResource(R.string.empty_visibility_everyone)
                    Visibility.PAIRED_ONLY -> stringResource(R.string.empty_visibility_paired)
                    Visibility.OFF -> stringResource(R.string.empty_visibility_off)
                    null -> ""
                },
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
            Spacer(Modifier.height(24.dp))
            OutlinedButton(onClick = onOpenPairing) {
                Icon(Icons.Outlined.QrCode2, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(8.dp))
                Text(stringResource(R.string.action_pair_device))
            }
            // The row that offers this lives in the list this state replaces.
            if (internetEnabled) {
                Spacer(Modifier.height(8.dp))
                OutlinedButton(onClick = onOtherDevice) {
                    Icon(Icons.Outlined.Public, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text(stringResource(R.string.other_device_title))
                }
            }
        }
    }
}
