package com.rc.android.ui

import android.os.SystemClock
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.runtime.State
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.hapticfeedback.HapticFeedback
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.PointerEventType
import androidx.compose.ui.input.pointer.PointerType
import androidx.compose.ui.input.pointer.isBackPressed
import androidx.compose.ui.input.pointer.isForwardPressed
import androidx.compose.ui.input.pointer.isPrimaryPressed
import androidx.compose.ui.input.pointer.isSecondaryPressed
import androidx.compose.ui.input.pointer.isTertiaryPressed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import com.rc.android.input.ExternalMouseButtons
import com.rc.android.input.ExternalMouseState
import com.rc.android.input.GameMouseCapture
import com.rc.android.model.HostCursor
import com.rc.android.model.MonitorInfo
import com.rc.android.model.RcUiState
import com.rc.android.model.SessionPhase
import com.rc.android.model.TouchMode
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import kotlin.math.abs
import kotlin.math.roundToInt

internal class FullscreenGestureBridge(
    val scope: CoroutineScope,
    val density: Density,
    val haptics: HapticFeedback,
    val doubleTapMaxDistPx: Float,
    val pinchSlopPx: Float,
    val hostCursor: State<HostCursor>,
    val currentState: () -> RcUiState,
    val currentMenuExpanded: () -> Boolean,
    val onMenuExpandedChange: (Boolean) -> Unit,
    val onExternalMouseActiveChange: (Boolean) -> Unit,
    val onCapsuleDimmed: () -> Unit,
    val onDismissDraftIme: () -> Unit,
    val onUserAdjustedViewport: () -> Unit,
    val cursorNormX: () -> Float,
    val cursorNormY: () -> Float,
    val setCursorNorm: (Float, Float) -> Unit,
    val setLastTapNorm: (Float, Float) -> Unit,
    val liveStreamToScreen: (Float, Float) -> Offset?,
    val liveMapToStream: (Offset, Boolean) -> Pair<Float, Float>?,
    val applyVentoTrackpadDelta: (Float, Float, Float, (Float, Float) -> Unit) -> Unit,
    val applyLocalPinchPan: (Offset, Offset?, Float, Float, Boolean) -> Unit,
    val applyLocalPan: (Float, Float) -> Unit,
    val computeEdgeAutoPanTarget: (Offset) -> Pair<Float, Float>?,
    val edgeAutoPan: (Offset) -> Boolean,
    val onCancelScrollFling: () -> Unit,
    val onStartScrollFling: (Float, Float) -> Unit,
    val onCancelLongPressRing: () -> Unit,
    val onStartLongPressRing: (Offset, Long) -> Unit,
    val onDirectHoldArmedPos: (Offset?) -> Unit,
    val onDirectDragPos: (Offset?) -> Unit,
    val triggerRipple: (Offset, Boolean) -> Unit,
    val holdBuzz: () -> Unit,
    val onMouseMove: (Float, Float) -> Unit,
    val onMouseButton: (Int, Boolean) -> Unit,
    val onPen: (Int, Float, Float, Float, Int, Int, Int) -> Unit,
    val onWheel: (Int, Boolean) -> Unit,
    val onReleaseModifiers: () -> Unit,
    val onToggleKeyboard: () -> Unit,
)

internal fun Modifier.externalMousePointerInput(
    externalMouseState: ExternalMouseState,
    gameMouse: GameMouseCapture?,
    bridge: FullscreenGestureBridge,
): Modifier = this.pointerInput(externalMouseState) {
    awaitPointerEventScope {
        while (true) {
            val event = awaitPointerEvent(PointerEventPass.Initial)
            val mouseChange = event.changes.firstOrNull { it.type == PointerType.Mouse } ?: continue
            // Ordinary events still belong to this handler until the OS grants capture.
            if (gameMouse?.granted == true) continue
            val now = SystemClock.uptimeMillis()
            val buttons = ExternalMouseButtons.fromFlags(
                primary = event.buttons.isPrimaryPressed,
                secondary = event.buttons.isSecondaryPressed,
                tertiary = event.buttons.isTertiaryPressed,
                back = event.buttons.isBackPressed,
                forward = event.buttons.isForwardPressed,
            )

            fun moveMouseTo(pos: Offset) {
                bridge.liveMapToStream(pos, true)?.let { (nx, ny) ->
                    bridge.setCursorNorm(nx, ny)
                    bridge.setLastTapNorm(nx, ny)
                    bridge.onMouseMove(nx, ny)
                }
            }

            when (event.type) {
                PointerEventType.Enter, PointerEventType.Move -> {
                    bridge.onExternalMouseActiveChange(true)
                    moveMouseTo(mouseChange.position)
                    externalMouseState.onMove(
                        pressed = mouseChange.pressed,
                        buttons = buttons,
                        nowMs = now,
                        sendMouseButton = bridge.onMouseButton,
                    )
                    if (mouseChange.pressed) {
                        event.changes.forEach { it.consume() }
                        bridge.edgeAutoPan(mouseChange.position)
                    }
                }
                PointerEventType.Exit -> {
                    bridge.onExternalMouseActiveChange(false)
                }
                PointerEventType.Press -> {
                    bridge.onExternalMouseActiveChange(true)
                    event.changes.forEach { it.consume() }
                    bridge.onCapsuleDimmed()
                    bridge.onDismissDraftIme()
                    bridge.onUserAdjustedViewport()
                    if (bridge.currentMenuExpanded()) {
                        bridge.onMenuExpandedChange(false)
                        continue
                    }
                    moveMouseTo(mouseChange.position)
                    externalMouseState.onPress(
                        buttons = buttons,
                        nowMs = now,
                        sendMouseButton = bridge.onMouseButton,
                    )
                }
                PointerEventType.Release -> {
                    event.changes.forEach { it.consume() }
                    moveMouseTo(mouseChange.position)
                    val stillPressed = event.changes.any { it.type == PointerType.Mouse && it.pressed }
                    externalMouseState.onRelease(
                        stillPressed = stillPressed,
                        buttons = buttons,
                        nowMs = now,
                        sendMouseButton = bridge.onMouseButton,
                    )
                    if (!stillPressed) {
                        bridge.onReleaseModifiers()
                    }
                }
                else -> {}
            }
        }
    }
}

@OptIn(ExperimentalComposeUiApi::class)
internal fun Modifier.trackpadGestureInput(
    allowDirectMultiTouch: Boolean,
    bridge: FullscreenGestureBridge,
): Modifier = this.pointerInput(allowDirectMultiTouch) {
    val touchSlop = viewConfiguration.touchSlop
    val dragMicroSlopPx = with(bridge.density) { 6.dp.toPx() }
    var pendingTapJob: Job? = null
    var directEdgeJob: Job? = null
    var directEdgeDragPos = Offset.Zero

    fun moveDirectMouseTo(pos: Offset) {
        bridge.liveMapToStream(pos, true)?.let { (x, y) ->
            bridge.setLastTapNorm(x, y)
            bridge.onMouseMove(x, y)
        }
    }

    fun syncDirectEdgeAutoPan() {
        if (bridge.computeEdgeAutoPanTarget(directEdgeDragPos) != null) {
            if (directEdgeJob?.isActive != true) {
                directEdgeJob = bridge.scope.launch {
                    while (true) {
                        delay(16L)
                        if (bridge.edgeAutoPan(directEdgeDragPos)) moveDirectMouseTo(directEdgeDragPos) else break
                    }
                }
            }
        } else {
            directEdgeJob?.cancel()
            directEdgeJob = null
        }
    }

    lateinit var trackpadCtrl: TrackpadGestureController
    trackpadCtrl = TrackpadGestureController(
        touchSlop = touchSlop,
        dragMicroSlopPx = dragMicroSlopPx,
        doubleTapMaxDistPx = bridge.doubleTapMaxDistPx,
        pinchSlopPx = bridge.pinchSlopPx,
        densityScale = bridge.density.density,
        callbacks = object : TrackpadCallbacks {
            override fun currentCursor(): Pair<Float, Float> = bridge.cursorNormX() to bridge.cursorNormY()
            override fun sendMouseMove(nx: Float, ny: Float) {
                bridge.onMouseMove(nx, ny)
            }
            override fun sendMouseButton(button: Int, down: Boolean) {
                bridge.onMouseButton(button, down)
            }
            override fun applyTrackpadDelta(dx: Float, dy: Float, dtMs: Float, forceSend: Boolean) {
                bridge.applyVentoTrackpadDelta(dx, dy, dtMs) { nx, ny ->
                    bridge.onMouseMove(nx, ny)
                }
            }
            override fun onLocalPinchPan(centroid: Offset, prevCentroid: Offset?, span: Float, prevSpan: Float) {
                bridge.applyLocalPinchPan(centroid, prevCentroid, span, prevSpan, true)
            }
            override fun sendWheel(delta: Int, horizontal: Boolean) {
                bridge.onWheel(delta, horizontal)
            }
            override fun onTwoFingerScrollFling(vxUnitsPerSec: Float, vyUnitsPerSec: Float) {
                bridge.onStartScrollFling(vxUnitsPerSec, vyUnitsPerSec)
            }
            override fun onTapDragArmedHaptic() {
                bridge.haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
            }
            override fun onLongPressRightBuzz() {
                bridge.onCancelLongPressRing()
                bridge.holdBuzz()
            }
            override fun onRightClickHaptic() {
                bridge.haptics.performHapticFeedback(HapticFeedbackType.LongPress)
            }
            override fun onThreeFingerHaptic() {
                bridge.haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
            }
            override fun onRippleAtCursor(isRight: Boolean) {
                val rPos = bridge.liveStreamToScreen(bridge.cursorNormX(), bridge.cursorNormY()) ?: return
                bridge.triggerRipple(rPos, isRight)
            }
            override fun onReleaseModifiers() {
                bridge.onReleaseModifiers()
            }
            override fun onToggleKeyboard() {
                bridge.onToggleKeyboard()
            }
            override fun schedulePendingTapFlush(token: Long, delayMs: Long) {
                pendingTapJob?.cancel()
                pendingTapJob = bridge.scope.launch {
                    delay(delayMs)
                    trackpadCtrl.onPendingTapTimeout(token)
                }
            }
            override fun cancelPendingTapFlush() {
                pendingTapJob?.cancel()
                pendingTapJob = null
            }
        },
    )

    val directCtrl = DirectGestureController(
        touchSlop = touchSlop,
        pinchSlopPx = bridge.pinchSlopPx,
        densityScale = bridge.density.density,
        doubleTapMaxDistPx = bridge.doubleTapMaxDistPx,
        callbacks = object : DirectCallbacks {
            override fun onMouseTo(pos: Offset) = moveDirectMouseTo(pos)
            override fun sendMouseButton(button: Int, down: Boolean) {
                bridge.onMouseButton(button, down)
            }
            override fun onLocalPan(dx: Float, dy: Float) {
                bridge.applyLocalPan(dx, dy)
            }
            override fun onLocalPinchPan(
                centroid: Offset,
                prevCentroid: Offset?,
                span: Float,
                prevSpan: Float,
            ) {
                bridge.applyLocalPinchPan(centroid, prevCentroid, span, prevSpan, false)
            }
            override fun sendWheel(delta: Int, horizontal: Boolean) {
                bridge.onWheel(delta, horizontal)
            }
            override fun onTwoFingerScrollFling(vxUnitsPerSec: Float, vyUnitsPerSec: Float) {
                bridge.onStartScrollFling(vxUnitsPerSec, vyUnitsPerSec)
            }
            override fun onHoldArmed(pos: Offset) {
                bridge.onCancelLongPressRing()
                bridge.onDirectHoldArmedPos(pos)
            }
            override fun onHoldCleared() {
                bridge.onDirectHoldArmedPos(null)
            }
            override fun onDragHaptic() {
                bridge.haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
            }
            override fun onDragStarted(pos: Offset) {
                directEdgeDragPos = pos
                bridge.onDirectDragPos(pos)
                syncDirectEdgeAutoPan()
            }
            override fun onDragMoved(pos: Offset) {
                directEdgeDragPos = pos
                bridge.onDirectDragPos(pos)
                syncDirectEdgeAutoPan()
            }
            override fun onDragEnded() {
                directEdgeJob?.cancel()
                directEdgeJob = null
                bridge.onDirectDragPos(null)
            }
            override fun onHoldBuzz() {
                bridge.onCancelLongPressRing()
                bridge.holdBuzz()
            }
            override fun onThreeFingerHaptic() {
                bridge.haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
            }
            override fun onRipple(pos: Offset, isRight: Boolean) {
                bridge.triggerRipple(pos, isRight)
            }
            override fun onReleaseModifiers() = bridge.onReleaseModifiers()
            override fun onToggleKeyboard() = bridge.onToggleKeyboard()
        },
    )

    try {
        awaitEachGesture {
            val firstDown = awaitFirstDown(requireUnconsumed = false)
            val st = bridge.currentState()
            if (firstDown.type == PointerType.Mouse || (allowDirectMultiTouch && firstDown.type == PointerType.Touch &&
                st.nativeMultiTouch && st.hostSupportsMultiTouch && st.touchMode == TouchMode.Direct &&
                st.sessionPhase == SessionPhase.Connected && !bridge.currentMenuExpanded())) {
                return@awaitEachGesture
            }
            firstDown.consume()
            bridge.onCancelScrollFling()
            bridge.onCancelLongPressRing()
            bridge.onDirectHoldArmedPos(null)
            // Touching the picture puts the capsule away at once (small + faded),
            // and immediately blurs the Morph Bar Draft box so dual-focus can never occur.
            // (Direct IME mode stays open so tapping remote PC text boxes works seamlessly.)
            bridge.onCapsuleDimmed()
            bridge.onDismissDraftIme()
            bridge.onUserAdjustedViewport()

            if (bridge.currentMenuExpanded()) {
                trackpadCtrl.cancelPendingTap()
                bridge.onMenuExpandedChange(false)
                do {
                    val ev = awaitPointerEvent()
                    ev.changes.forEach { it.consume() }
                } while (ev.changes.any { it.pressed })
                return@awaitEachGesture
            }

            // 1. Hardware Stylus / Pen path (PT_PEN with pressure in BOTH modes)
            if (allowDirectMultiTouch && (firstDown.type == PointerType.Stylus || firstDown.type == PointerType.Eraser)) {
                trackpadCtrl.flushPendingTap()
                val flags = if (firstDown.type == PointerType.Eraser) 2 else 0
                bridge.liveMapToStream(firstDown.position, true)?.let { (nx, ny) ->
                    bridge.onPen(1, nx, ny, firstDown.pressure, 0, 0, flags)
                }
                var lastNorm = bridge.liveMapToStream(firstDown.position, true) ?: (0.5f to 0.5f)
                try {
                    while (true) {
                        val ev = awaitPointerEvent()
                        ev.changes.forEach { it.consume() }
                        val pen = ev.changes.firstOrNull { it.id == firstDown.id } ?: ev.changes.firstOrNull()
                        if (pen == null || !pen.pressed) {
                            val endNorm = pen?.let { bridge.liveMapToStream(it.position, true) } ?: lastNorm
                            bridge.onPen(3, endNorm.first, endNorm.second, 0f, 0, 0, flags)
                            break
                        }
                        for (h in pen.historical) {
                            bridge.liveMapToStream(h.position, true)?.let { (nx, ny) ->
                                lastNorm = nx to ny
                                bridge.onPen(2, nx, ny, pen.pressure, 0, 0, flags)
                            }
                        }
                        bridge.liveMapToStream(pen.position, true)?.let { (nx, ny) ->
                            lastNorm = nx to ny
                            bridge.onPen(2, nx, ny, pen.pressure, 0, 0, flags)
                        }
                    }
                } finally {
                    // Nothing lingering
                }
                return@awaitEachGesture
            }

            // 2. Direct Touch Mode (unified across all zoom levels):
            //    1-finger tap = immediate left-click, 1-finger swipe = pan canvas,
            //    1-finger hold (250ms) -> lift (<18dp) = right-click, drag (>=18dp) = left-drag / text select.
            val useDirect = allowDirectMultiTouch && st.touchMode == TouchMode.Direct

            if (useDirect) {
                trackpadCtrl.flushPendingTap()
                directCtrl.onFirstDown(firstDown.position, SystemClock.uptimeMillis())
                if (directCtrl.mode == DirectGesture.Pending) {
                    bridge.onStartLongPressRing(firstDown.position, DIRECT_LONG_PRESS_MS)
                }
                try {
                    while (true) {
                        val remaining = directCtrl.longPressRemainingMs(SystemClock.uptimeMillis())
                        if (remaining != null && remaining <= 0L) {
                            directCtrl.onLongPressTimeout()
                            bridge.onCancelLongPressRing()
                            continue
                        }
                        val event = if (remaining != null) {
                            withTimeoutOrNull(remaining) { awaitPointerEvent() }
                        } else {
                            awaitPointerEvent()
                        }
                        if (event == null) {
                            directCtrl.onLongPressTimeout()
                            bridge.onCancelLongPressRing()
                            continue
                        }
                        event.changes.forEach { it.consume() }
                        val pressed = event.changes.filter { it.pressed }.map { it.position }
                        val done = directCtrl.onPointerUpdate(pressed, SystemClock.uptimeMillis())
                        if (directCtrl.mode != DirectGesture.Pending) {
                            bridge.onCancelLongPressRing()
                        }
                        if (done) {
                            break
                        }
                    }
                } finally {
                    bridge.onCancelLongPressRing()
                    directEdgeJob?.cancel()
                    directEdgeJob = null
                    bridge.onDirectHoldArmedPos(null)
                    bridge.onDirectDragPos(null)
                    directCtrl.onGestureFinally()
                }
                return@awaitEachGesture
            }

            // 3. Precision Trackpad Mode (laptop Precision Touchpad: deferred Tap 1 for tap-and-drag,
            //    no cursor fling, long-press / 2-finger tap = right-click, 2-finger pinch/pan canvas)
            // The mouse at the computer may have moved the cursor: start from where it shows.
            bridge.hostCursor.value.takeIf { it.visible }?.let {
                bridge.setCursorNorm(it.normX, it.normY)
            }
            trackpadCtrl.onFirstDown(firstDown.position, SystemClock.uptimeMillis())
            if (trackpadCtrl.mode == PadGesture.Pending) {
                bridge.liveStreamToScreen(bridge.cursorNormX(), bridge.cursorNormY())?.let {
                    bridge.onStartLongPressRing(it, GESTURE_LONG_PRESS_MS)
                }
            }
            try {
                while (true) {
                    val remaining = trackpadCtrl.longPressRemainingMs(SystemClock.uptimeMillis())
                    if (remaining != null && remaining <= 0L) {
                        trackpadCtrl.onLongPressTimeout()
                        bridge.onCancelLongPressRing()
                        continue
                    }
                    val event = if (remaining != null) {
                        withTimeoutOrNull(remaining) { awaitPointerEvent() }
                    } else {
                        awaitPointerEvent()
                    }
                    if (event == null) {
                        trackpadCtrl.onLongPressTimeout()
                        bridge.onCancelLongPressRing()
                        continue
                    }
                    event.changes.forEach { it.consume() }
                    val pressed = event.changes.filter { it.pressed }.map { it.position }
                    val done = trackpadCtrl.onPointerUpdate(pressed, SystemClock.uptimeMillis())
                    if (trackpadCtrl.mode != PadGesture.Pending) {
                        bridge.onCancelLongPressRing()
                    }
                    if (done) {
                        break
                    }
                }
            } finally {
                bridge.onCancelLongPressRing()
                trackpadCtrl.onGestureFinally()
            }
        }
    } finally {
        bridge.onCancelLongPressRing()
        bridge.onCancelScrollFling()
        bridge.onDirectHoldArmedPos(null)
        bridge.onDirectDragPos(null)
        trackpadCtrl.cancelPendingTap()
    }
}

internal data class AutoFocusViewport(
    val zoomScale: Float,
    val panX: Float,
    val panY: Float,
)

internal fun computeWindowAutoFocus(
    rx: Float,
    ry: Float,
    rw: Float,
    rh: Float,
    cw: Float,
    ch: Float,
    sw: Int,
    sh: Int,
    maxZoom: Float = 6.0f,
): AutoFocusViewport? {
    if (cw <= 0f || ch <= 0f || rw <= 0.02f || rh <= 0.02f) return null
    val (baseW, baseH) = computeVideoRect(cw, ch, sw, sh) ?: return null
    val fitZoomX = cw / (rw * baseW)
    val fitZoomY = ch / (rh * baseH)
    val targetZoom = (minOf(fitZoomX, fitZoomY) * 0.98f).coerceIn(1f, maxZoom)
    val scaledW = baseW * targetZoom
    val scaledH = baseH * targetZoom
    val cx = (rx + rw * 0.5f).coerceIn(0f, 1f)
    val cy = (ry + rh * 0.5f).coerceIn(0f, 1f)
    val rawPanX = (0.5f - cx) * scaledW
    val rawPanY = (0.5f - cy) * scaledH
    val (clampedX, clampedY) = clampPanOffset(rawPanX, rawPanY, targetZoom, cw, ch, sw, sh)
    return AutoFocusViewport(targetZoom, clampedX, clampedY)
}

internal fun computeVideoRect(cw: Float, ch: Float, sw: Int, sh: Int): Pair<Float, Float>? {
    if (cw <= 0f || ch <= 0f) return null
    val streamAspect = (sw.coerceAtLeast(1).toFloat() / sh.coerceAtLeast(1).toFloat()).coerceIn(0.25f, 4.0f)
    val viewAspect = cw / ch
    return if (viewAspect > streamAspect) {
        (ch * streamAspect) to ch
    } else {
        cw to (cw / streamAspect)
    }
}

/**
 * Smallest on-screen side of the cursor image box. A standard 32 px Windows cursor box holds an
 * arrow about 60% of its height, so the arrow itself stays near 10dp when zoomed far out.
 */
internal const val MIN_CURSOR_BOX_DP = 16f

internal data class CursorOverlayRect(
    val offX: Int,
    val offY: Int,
    val drawW: Int,
    val drawH: Int,
)

internal fun computeCursorOverlayRect(
    cursorX: Float,
    cursorY: Float,
    rawW: Int,
    rawH: Int,
    dispW: Int,
    dispH: Int,
    hotX: Int,
    hotY: Int,
    hostToScreen: Float,
    minCursorSidePx: Float,
): CursorOverlayRect {
    val safeRawW = rawW.coerceAtLeast(1)
    val safeRawH = rawH.coerceAtLeast(1)
    val safeDispW = (if (dispW > 0) dispW else safeRawW).coerceAtLeast(1)
    val safeDispH = (if (dispH > 0) dispH else safeRawH).coerceAtLeast(1)
    val dispScale = maxOf(
        hostToScreen,
        minCursorSidePx / maxOf(safeDispW, safeDispH),
    )
    val drawW = (safeDispW * dispScale).roundToInt().coerceAtLeast(1)
    val drawH = (safeDispH * dispScale).roundToInt().coerceAtLeast(1)
    val offX = (cursorX - hotX * (drawW.toFloat() / safeRawW)).roundToInt()
    val offY = (cursorY - hotY * (drawH.toFloat() / safeRawH)).roundToInt()
    return CursorOverlayRect(offX = offX, offY = offY, drawW = drawW, drawH = drawH)
}

/**
 * Phone pixels per host desktop pixel for the video as currently shown: displayed video width
 * (fit rect × pinch zoom) over the host monitor's width in physical pixels. Falls back to the
 * stream width when the monitor size is unknown or doesn't match the stream's aspect ratio
 * (then the stream is assumed to be at desktop resolution).
 */
internal fun hostDesktopToScreenScale(
    cw: Float,
    ch: Float,
    sw: Int,
    sh: Int,
    monitor: MonitorInfo?,
    zoom: Float,
): Float {
    val (baseW, _) = computeVideoRect(cw, ch, sw, sh) ?: return 1f
    val streamW = sw.coerceAtLeast(1).toFloat()
    val streamAspect = streamW / sh.coerceAtLeast(1).toFloat()
    val desktopW = monitor
        ?.takeIf { it.width > 0 && it.height > 0 }
        ?.takeIf { abs(it.width.toFloat() / it.height - streamAspect) <= streamAspect * 0.03f }
        ?.width?.toFloat()
        ?: streamW
    return (baseW * zoom / desktopW).coerceAtLeast(0.01f)
}

internal fun clampPanOffset(
    px: Float,
    py: Float,
    scale: Float,
    cw: Float,
    ch: Float,
    sw: Int,
    sh: Int,
): Pair<Float, Float> {
    val vr = computeVideoRect(cw, ch, sw, sh) ?: return 0f to 0f
    val maxX = ((vr.first * scale - cw).coerceAtLeast(0f)) * 0.5f
    val maxY = ((vr.second * scale - ch).coerceAtLeast(0f)) * 0.5f
    return px.coerceIn(-maxX, maxX) to py.coerceIn(-maxY, maxY)
}

internal fun mapScreenToStream(
    offset: Offset,
    cw: Float,
    ch: Float,
    sw: Int,
    sh: Int,
    scale: Float,
    px: Float,
    py: Float,
    clamp: Boolean = true,
): Pair<Float, Float>? {
    val (baseW, baseH) = computeVideoRect(cw, ch, sw, sh) ?: return null
    // Exact mirror of GlVideoSurfaceView.drawFrame() & fragment shader uVideoRect math
    val scaledW = baseW * scale
    val scaledH = baseH * scale
    val left = cw * 0.5f + px - scaledW * 0.5f
    val top = ch * 0.5f + py - scaledH * 0.5f
    if (!clamp && (offset.x !in left..(left + scaledW) || offset.y !in top..(top + scaledH))) return null
    val nx = ((offset.x - left) / scaledW).coerceIn(0f, 1f)
    val ny = ((offset.y - top) / scaledH).coerceIn(0f, 1f)
    return nx to ny
}

internal fun mapStreamToScreen(
    nx: Float,
    ny: Float,
    cw: Float,
    ch: Float,
    sw: Int,
    sh: Int,
    scale: Float,
    px: Float,
    py: Float,
): Offset? {
    val (baseW, baseH) = computeVideoRect(cw, ch, sw, sh) ?: return null
    val scaledW = baseW * scale
    val scaledH = baseH * scale
    val left = cw * 0.5f + px - scaledW * 0.5f
    val top = ch * 0.5f + py - scaledH * 0.5f
    return Offset(
        left + nx.coerceIn(0f, 1f) * scaledW,
        top + ny.coerceIn(0f, 1f) * scaledH,
    )
}
