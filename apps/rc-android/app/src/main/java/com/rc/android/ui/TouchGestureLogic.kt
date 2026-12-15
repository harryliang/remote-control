package com.rc.android.ui

import androidx.compose.ui.geometry.Offset
import kotlin.math.abs

internal const val GESTURE_LONG_PRESS_MS = 260L
internal const val DIRECT_LONG_PRESS_MS = 250L
internal const val DIRECT_HOLD_DRAG_SLOP_DP = 18f
internal const val DIRECT_DOUBLE_TAP_WINDOW_MS = 400L
internal const val DIRECT_DOUBLE_TAP_MAX_DIST_DP = 44f
internal const val GESTURE_LONG_PRESS_RING_DELAY_MS = 100L
internal const val TRACKPAD_DOUBLE_TAP_WINDOW_MS = 135L
internal const val TRACKPAD_DOUBLE_TAP_LIFT_MAX_MS = 260L
internal const val TWO_FINGER_TAP_MAX_MS = 270L
internal const val THREE_FINGER_TAP_MAX_MS = 280L

internal enum class PadGesture {
    Pending,
    TrackpadMove,
    TapDragArmed,
    Dragging,
    LongPressed,
    TwoPending,
    TwoPinchLocal,
    TwoScroll,
    ThreePending,
    Done,
}

internal enum class DirectGesture {
    Pending,
    Pan,
    Drag,
    Hold,
    TwoPending,
    TwoPinch,
    TwoScroll,
    Three,
    Done,
}

internal interface TrackpadCallbacks {
    fun currentCursor(): Pair<Float, Float>
    fun sendMouseMove(nx: Float, ny: Float)
    fun sendMouseButton(button: Int, down: Boolean)
    fun applyTrackpadDelta(dx: Float, dy: Float, dtMs: Float, forceSend: Boolean)
    fun onLocalPinchPan(centroid: Offset, prevCentroid: Offset?, span: Float, prevSpan: Float)
    fun sendWheel(delta: Int, horizontal: Boolean)
    fun onTwoFingerScrollFling(vxUnitsPerSec: Float, vyUnitsPerSec: Float) {}
    fun onTapDragArmedHaptic()
    fun onLongPressRightBuzz()
    fun onRightClickHaptic()
    fun onThreeFingerHaptic()
    fun onRippleAtCursor(isRight: Boolean)
    fun onReleaseModifiers()
    fun onToggleKeyboard()
    fun schedulePendingTapFlush(token: Long, delayMs: Long)
    fun cancelPendingTapFlush()
}

/**
 * Pure laptop Precision Touchpad state machine:
 * - Single tap is held back for [doubleTapWindowMs] so a quick second tap-and-hold starts a clean
 *   single-button drag without sending WM_LBUTTONDBLCLK (no accidental title-bar maximize / file open).
 * - Second tap lifted quickly without moving past [dragMicroSlopPx] completes a clean double-click on lift.
 * - Single-finger long-press ([longPressTimeoutMs]) is strictly right-click on lift (never drag).
 * - Two-finger tap is also right-click. No cursor fling on lift.
 * - Two-finger parallel drag always scrolls naturally (vertical & horizontal) with gentle fling inertia.
 * - Two-finger pinch zooms & pans the canvas.
 * - Three-finger tap toggles the keyboard bar.
 */
internal class TrackpadGestureController(
    private val touchSlop: Float,
    private val dragMicroSlopPx: Float,
    private val doubleTapMaxDistPx: Float,
    @Suppress("UNUSED_PARAMETER") pinchSlopPx: Float,
    private val callbacks: TrackpadCallbacks,
    private val densityScale: Float = 1f,
    private val longPressTimeoutMs: Long = GESTURE_LONG_PRESS_MS,
    private val doubleTapWindowMs: Long = TRACKPAD_DOUBLE_TAP_WINDOW_MS,
    private val doubleTapLiftMaxMs: Long = TRACKPAD_DOUBLE_TAP_LIFT_MAX_MS,
    private val twoFingerTapMaxMs: Long = TWO_FINGER_TAP_MAX_MS,
    private val threeFingerTapMaxMs: Long = THREE_FINGER_TAP_MAX_MS,
) {
    private data class PendingTap(
        val token: Long,
        val upMs: Long,
        val upPos: Offset,
        val cursorX: Float,
        val cursorY: Float,
    )

    private var nextTapToken = 0L
    private var pendingTap: PendingTap? = null

    var mode: PadGesture = PadGesture.Done
        private set
    var leftButtonDown: Boolean = false
        private set

    private var startPos = Offset.Zero
    private var downTime = 0L
    private var prevSinglePos = Offset.Zero
    private var prevMoveMs = 0L

    private var multiDownMs = 0L
    private var multiStartCentroid = Offset.Zero
    private var multiStartSpan = 0f
    private var prevCentroid: Offset? = null
    private var prevPinchSpan = 0f
    private var prevScrollMs = 0L
    private val scrollEmitter = TwoFingerScrollEmitter(densityScale)

    fun hasPendingTap(): Boolean = pendingTap != null

    /** Remaining ms until single-finger long-press fires, or null if no timer applies. */
    fun longPressRemainingMs(nowMs: Long): Long? {
        if (mode != PadGesture.Pending) return null
        return (longPressTimeoutMs - (nowMs - downTime)).coerceAtLeast(0L)
    }

    fun flushPendingTap() {
        val tap = pendingTap ?: return
        pendingTap = null
        callbacks.cancelPendingTapFlush()
        callbacks.sendMouseMove(tap.cursorX, tap.cursorY)
        callbacks.sendMouseButton(0, true)
        callbacks.sendMouseButton(0, false)
        callbacks.onReleaseModifiers()
    }

    fun cancelPendingTap() {
        if (pendingTap != null) {
            pendingTap = null
            callbacks.cancelPendingTapFlush()
        }
    }

    fun onPendingTapTimeout(token: Long) {
        if (pendingTap?.token == token) {
            flushPendingTap()
        }
    }

    fun onFirstDown(pos: Offset, nowMs: Long) {
        startPos = pos
        downTime = nowMs
        prevSinglePos = pos
        prevMoveMs = nowMs
        leftButtonDown = false
        prevCentroid = null
        prevPinchSpan = 0f
        prevScrollMs = nowMs
        scrollEmitter.reset()

        val tap = pendingTap
        if (tap != null) {
            val withinTime = (nowMs - tap.upMs) <= doubleTapWindowMs
            val withinDist = (pos - tap.upPos).getDistance() <= doubleTapMaxDistPx
            if (withinTime && withinDist) {
                // Consume Tap 1 without ever sending Click 1: immediately engage LeftDown so
                // dragging starts cleanly from a single button press, and lifting quickly finishes
                // a double-click on lift.
                pendingTap = null
                callbacks.cancelPendingTapFlush()
                val (cx, cy) = callbacks.currentCursor()
                callbacks.sendMouseMove(cx, cy)
                callbacks.sendMouseButton(0, true)
                leftButtonDown = true
                callbacks.onTapDragArmedHaptic()
                mode = PadGesture.TapDragArmed
                return
            } else {
                flushPendingTap()
            }
        }
        mode = PadGesture.Pending
    }

    fun onLongPressTimeout() {
        if (mode != PadGesture.Pending) return
        mode = PadGesture.LongPressed
        callbacks.onLongPressRightBuzz()
        callbacks.onRippleAtCursor(isRight = true)
        val (cx, cy) = callbacks.currentCursor()
        callbacks.sendMouseMove(cx, cy)
        callbacks.sendMouseButton(1, true)
        callbacks.sendMouseButton(1, false)
        callbacks.onReleaseModifiers()
    }

    /**
     * Handles a pointer event update with the list of currently pressed finger positions.
     * Returns `true` when the gesture has finished (all fingers lifted).
     */
    fun onPointerUpdate(pressed: List<Offset>, nowMs: Long): Boolean {
        if (pressed.isEmpty()) {
            finishOnAllUp(nowMs)
            return true
        }

        // 3+ fingers: quick 3-finger tap = toggle keyboard
        if (pressed.size >= 3) {
            releaseLeftIfHeld()
            val centroid = centroidOf(pressed)
            if (mode != PadGesture.ThreePending && mode != PadGesture.Done) {
                mode = PadGesture.ThreePending
                multiDownMs = nowMs
                multiStartCentroid = centroid
            } else if (mode == PadGesture.ThreePending &&
                (centroid - multiStartCentroid).getDistance() > touchSlop * 1.2f
            ) {
                mode = PadGesture.Done
            }
            return false
        }

        // 2 fingers: quick tap = right click; pinch = zoom & pan canvas; parallel drag = natural scroll
        if (pressed.size == 2) {
            releaseLeftIfHeld()
            val centroid = Offset(
                (pressed[0].x + pressed[1].x) * 0.5f,
                (pressed[0].y + pressed[1].y) * 0.5f,
            )
            val span = (pressed[0] - pressed[1]).getDistance()
            when (mode) {
                PadGesture.Pending,
                PadGesture.TrackpadMove,
                PadGesture.TapDragArmed,
                PadGesture.Dragging -> {
                    mode = PadGesture.TwoPending
                    multiDownMs = nowMs
                    multiStartCentroid = centroid
                    multiStartSpan = span
                    prevCentroid = centroid
                    prevPinchSpan = span
                    prevScrollMs = nowMs
                }
                PadGesture.TwoPending -> {
                    val spanDiff = abs(span - multiStartSpan)
                    val moveDist = (centroid - multiStartCentroid).getDistance()
                    val twoDecisionSlop = maxOf(touchSlop, 12f * densityScale)
                    if (spanDiff > twoDecisionSlop || moveDist > twoDecisionSlop) {
                        val isPinch = spanDiff >= moveDist * 0.65f && spanDiff > touchSlop
                        if (isPinch) {
                            mode = PadGesture.TwoPinchLocal
                            callbacks.onLocalPinchPan(centroid, prevCentroid, span, prevPinchSpan)
                        } else {
                            mode = PadGesture.TwoScroll
                            scrollEmitter.reset()
                            val dtMs = (nowMs - multiDownMs).coerceAtLeast(1L)
                            scrollEmitter.feed(
                                dx = centroid.x - multiStartCentroid.x,
                                dy = centroid.y - multiStartCentroid.y,
                                dtMs = dtMs,
                                sendWheel = callbacks::sendWheel,
                            )
                            prevScrollMs = nowMs
                        }
                        prevCentroid = centroid
                        prevPinchSpan = span
                    }
                }
                PadGesture.TwoPinchLocal -> {
                    callbacks.onLocalPinchPan(centroid, prevCentroid, span, prevPinchSpan)
                    prevCentroid = centroid
                    prevPinchSpan = span
                }
                PadGesture.TwoScroll -> {
                    val prev = prevCentroid
                    if (prev != null) {
                        val dtMs = (nowMs - prevScrollMs).coerceAtLeast(1L)
                        scrollEmitter.feed(
                            dx = centroid.x - prev.x,
                            dy = centroid.y - prev.y,
                            dtMs = dtMs,
                            sendWheel = callbacks::sendWheel,
                        )
                    }
                    prevCentroid = centroid
                    prevPinchSpan = span
                    prevScrollMs = nowMs
                }
                PadGesture.LongPressed, PadGesture.ThreePending, PadGesture.Done -> {}
            }
            return false
        }

        // Single finger remaining
        val pos = pressed[0]
        when (mode) {
            PadGesture.TwoPending, PadGesture.ThreePending -> {
                // Wait for the remaining finger to lift cleanly so tap-count completes.
            }
            PadGesture.TwoPinchLocal -> {
                mode = PadGesture.Done
            }
            PadGesture.TwoScroll -> {
                scrollEmitter.emitFling(nowMs - prevScrollMs, callbacks::onTwoFingerScrollFling)
                mode = PadGesture.Done
            }
            PadGesture.Done -> {}
            PadGesture.Pending -> {
                if ((pos - startPos).getDistance() > touchSlop) {
                    mode = PadGesture.TrackpadMove
                    prevSinglePos = pos
                    prevMoveMs = nowMs
                    callbacks.applyTrackpadDelta(
                        dx = pos.x - startPos.x,
                        dy = pos.y - startPos.y,
                        dtMs = (nowMs - downTime).coerceAtLeast(1L).toFloat(),
                        forceSend = false,
                    )
                }
            }
            PadGesture.TrackpadMove -> {
                val dx = pos.x - prevSinglePos.x
                val dy = pos.y - prevSinglePos.y
                val dt = (nowMs - prevMoveMs).coerceAtLeast(1L).toFloat()
                prevSinglePos = pos
                prevMoveMs = nowMs
                callbacks.applyTrackpadDelta(dx, dy, dt, forceSend = false)
            }
            PadGesture.TapDragArmed -> {
                if ((pos - startPos).getDistance() > dragMicroSlopPx) {
                    mode = PadGesture.Dragging
                    prevSinglePos = pos
                    prevMoveMs = nowMs
                    callbacks.applyTrackpadDelta(
                        dx = pos.x - startPos.x,
                        dy = pos.y - startPos.y,
                        dtMs = (nowMs - downTime).coerceAtLeast(1L).toFloat(),
                        forceSend = true,
                    )
                }
            }
            PadGesture.Dragging -> {
                val dx = pos.x - prevSinglePos.x
                val dy = pos.y - prevSinglePos.y
                val dt = (nowMs - prevMoveMs).coerceAtLeast(1L).toFloat()
                prevSinglePos = pos
                prevMoveMs = nowMs
                callbacks.applyTrackpadDelta(dx, dy, dt, forceSend = false)
            }
            PadGesture.LongPressed -> {
                // Stay in LongPressed until lift (strictly right-click; never switches to drag).
            }
        }
        return false
    }

    private fun finishOnAllUp(upMs: Long) {
        when (mode) {
            PadGesture.Pending -> {
                val (cx, cy) = callbacks.currentCursor()
                val token = ++nextTapToken
                pendingTap = PendingTap(token, upMs, startPos, cx, cy)
                callbacks.onRippleAtCursor(isRight = false)
                callbacks.schedulePendingTapFlush(token, doubleTapWindowMs)
            }
            PadGesture.TrackpadMove -> {
                val (cx, cy) = callbacks.currentCursor()
                callbacks.sendMouseMove(cx, cy)
            }
            PadGesture.TapDragArmed -> {
                if (leftButtonDown) {
                    callbacks.sendMouseButton(0, false)
                    leftButtonDown = false
                }
                if (upMs - downTime <= doubleTapLiftMaxMs) {
                    val (cx, cy) = callbacks.currentCursor()
                    callbacks.onRippleAtCursor(isRight = false)
                    callbacks.sendMouseMove(cx, cy)
                    callbacks.sendMouseButton(0, true)
                    callbacks.sendMouseButton(0, false)
                }
                callbacks.onReleaseModifiers()
            }
            PadGesture.Dragging -> {
                if (leftButtonDown) {
                    val (cx, cy) = callbacks.currentCursor()
                    callbacks.sendMouseMove(cx, cy)
                    callbacks.sendMouseButton(0, false)
                    leftButtonDown = false
                    callbacks.onReleaseModifiers()
                }
            }
            PadGesture.LongPressed -> {
                // Right-click already fired immediately on timeout; lift is a clean no-op.
            }
            PadGesture.TwoPending -> {
                if (upMs - multiDownMs <= twoFingerTapMaxMs) {
                    callbacks.onRightClickHaptic()
                    callbacks.onRippleAtCursor(isRight = true)
                    val (cx, cy) = callbacks.currentCursor()
                    callbacks.sendMouseMove(cx, cy)
                    callbacks.sendMouseButton(1, true)
                    callbacks.sendMouseButton(1, false)
                    callbacks.onReleaseModifiers()
                }
            }
            PadGesture.ThreePending -> {
                if (upMs - multiDownMs <= threeFingerTapMaxMs) {
                    callbacks.onThreeFingerHaptic()
                    callbacks.onToggleKeyboard()
                }
            }
            PadGesture.TwoScroll -> {
                scrollEmitter.emitFling(upMs - prevScrollMs, callbacks::onTwoFingerScrollFling)
            }
            PadGesture.TwoPinchLocal, PadGesture.Done -> {}
        }
        mode = PadGesture.Done
    }

    /** Called from `finally` if the gesture coroutine is cancelled mid-gesture. */
    fun onGestureFinally() {
        releaseLeftIfHeld()
        mode = PadGesture.Done
    }

    private fun releaseLeftIfHeld() {
        if (leftButtonDown) {
            callbacks.sendMouseButton(0, false)
            leftButtonDown = false
        }
    }
}

internal interface DirectCallbacks {
    fun onMouseTo(pos: Offset)
    fun sendMouseButton(button: Int, down: Boolean)
    fun onLocalPan(dx: Float, dy: Float) {}
    fun onLocalPinchPan(centroid: Offset, prevCentroid: Offset?, span: Float, prevSpan: Float)
    fun sendWheel(delta: Int, horizontal: Boolean)
    fun onTwoFingerScrollFling(vxUnitsPerSec: Float, vyUnitsPerSec: Float) {}
    fun onHoldArmed(pos: Offset) {}
    fun onHoldCleared() {}
    fun onDragHaptic() {}
    fun onDragStarted(pos: Offset)
    fun onDragMoved(pos: Offset)
    fun onDragEnded()
    fun onHoldBuzz()
    fun onThreeFingerHaptic()
    fun onRipple(pos: Offset, isRight: Boolean)
    fun onReleaseModifiers()
    fun onToggleKeyboard()
}

/**
 * Unified Direct Touch state machine (consistent across all zoom levels):
 * - 1-finger tap: immediate left-click at finger position (0ms delay; rapid taps = native double-click).
 * - 1-finger direct swipe (move > touchSlop before hold): pans the local canvas (no accidental drags;
 *   at 1.0x zoom it is a no-op so it never mutates remote desktop items).
 * - 1-finger hold ([longPressTimeoutMs], 250ms) -> Armed (`Hold`):
 *   - Lift within [holdDragSlopPx] (18dp deadzone): right-click at press point.
 *   - Drag past [holdDragSlopPx] (18dp): left-button drag / text selection anchored at the original
 *     press point, with edge auto-pan and lift releasing left button.
 * - 2-finger tap: right-click at midpoint.
 * - 2-finger parallel drag: natural scroll (vertical & horizontal) with gentle fling inertia.
 * - 2-finger pinch: zoom & pan canvas.
 * - 3-finger tap: toggle keyboard bar.
 */
internal class DirectGestureController(
    private val touchSlop: Float,
    @Suppress("UNUSED_PARAMETER") pinchSlopPx: Float,
    private val callbacks: DirectCallbacks,
    private val densityScale: Float = 1f,
    private val holdDragSlopPx: Float = DIRECT_HOLD_DRAG_SLOP_DP * densityScale,
    private val longPressTimeoutMs: Long = DIRECT_LONG_PRESS_MS,
    private val doubleTapWindowMs: Long = DIRECT_DOUBLE_TAP_WINDOW_MS,
    private val doubleTapMaxDistPx: Float = DIRECT_DOUBLE_TAP_MAX_DIST_DP * maxOf(densityScale, 1f),
    private val twoFingerTapMaxMs: Long = TWO_FINGER_TAP_MAX_MS,
    private val threeFingerTapMaxMs: Long = THREE_FINGER_TAP_MAX_MS,
) {
    var mode: DirectGesture = DirectGesture.Done
        private set
    var leftButtonDown: Boolean = false
        private set

    private var startPos = Offset.Zero
    private var tapTargetPos = Offset.Zero
    private var prevSinglePos = Offset.Zero
    private var downMs = 0L
    private var lastDragPos = Offset.Zero
    private var lastTapAnchorPos: Offset? = null
    private var lastTapUpMs = 0L
    private var isMultiTapCandidate = false
    private var multiDownMs = 0L
    private var multiStartCentroid = Offset.Zero
    private var multiStartSpan = 0f
    private var prevCentroid: Offset? = null
    private var prevSpan = 0f
    private var prevScrollMs = 0L
    private val scrollEmitter = TwoFingerScrollEmitter(densityScale)

    fun longPressRemainingMs(nowMs: Long): Long? {
        if (mode != DirectGesture.Pending) return null
        return (longPressTimeoutMs - (nowMs - downMs)).coerceAtLeast(0L)
    }

    fun onFirstDown(pos: Offset, nowMs: Long) {
        startPos = pos
        prevSinglePos = pos
        downMs = nowMs
        lastDragPos = pos
        leftButtonDown = false
        prevCentroid = null
        prevSpan = 0f
        prevScrollMs = nowMs
        scrollEmitter.reset()

        val anchor = lastTapAnchorPos
        if (anchor != null &&
            nowMs >= lastTapUpMs &&
            (nowMs - lastTapUpMs) <= doubleTapWindowMs &&
            (pos - anchor).getDistance() <= doubleTapMaxDistPx
        ) {
            tapTargetPos = anchor
            isMultiTapCandidate = true
        } else {
            tapTargetPos = pos
            isMultiTapCandidate = false
            lastTapAnchorPos = null
        }
        mode = DirectGesture.Pending
    }

    fun onLongPressTimeout() {
        if (mode != DirectGesture.Pending) return
        mode = DirectGesture.Hold
        isMultiTapCandidate = false
        lastTapAnchorPos = null
        callbacks.onHoldBuzz()
        callbacks.onHoldArmed(startPos)
    }

    fun onPointerUpdate(pressed: List<Offset>, nowMs: Long): Boolean {
        if (pressed.isEmpty()) {
            finishOnAllUp(nowMs)
            return true
        }

        if (pressed.size >= 3) {
            clearHoldIfArmed()
            releaseDragIfHeld()
            isMultiTapCandidate = false
            lastTapAnchorPos = null
            val centroid = centroidOf(pressed)
            if (mode != DirectGesture.Three && mode != DirectGesture.Done) {
                mode = DirectGesture.Three
                multiDownMs = nowMs
                multiStartCentroid = centroid
            } else if (mode == DirectGesture.Three &&
                (centroid - multiStartCentroid).getDistance() > touchSlop * 1.2f
            ) {
                mode = DirectGesture.Done
            }
            return false
        }

        if (pressed.size == 2) {
            clearHoldIfArmed()
            releaseDragIfHeld()
            isMultiTapCandidate = false
            lastTapAnchorPos = null
            val centroid = Offset(
                (pressed[0].x + pressed[1].x) * 0.5f,
                (pressed[0].y + pressed[1].y) * 0.5f,
            )
            val span = (pressed[0] - pressed[1]).getDistance()
            when (mode) {
                DirectGesture.Pending,
                DirectGesture.Pan,
                DirectGesture.Drag,
                DirectGesture.Hold -> {
                    mode = DirectGesture.TwoPending
                    multiDownMs = nowMs
                    multiStartCentroid = centroid
                    multiStartSpan = span
                    prevCentroid = centroid
                    prevSpan = span
                    prevScrollMs = nowMs
                }
                DirectGesture.TwoPending -> {
                    val spanDiff = abs(span - multiStartSpan)
                    val moveDist = (centroid - multiStartCentroid).getDistance()
                    val twoDecisionSlop = maxOf(touchSlop, 12f * densityScale)
                    if (spanDiff > twoDecisionSlop || moveDist > twoDecisionSlop) {
                        val isPinch = spanDiff >= moveDist * 0.65f && spanDiff > touchSlop
                        if (isPinch) {
                            mode = DirectGesture.TwoPinch
                            callbacks.onLocalPinchPan(centroid, prevCentroid, span, prevSpan)
                        } else {
                            mode = DirectGesture.TwoScroll
                            scrollEmitter.reset()
                            callbacks.onMouseTo(multiStartCentroid)
                            val dtMs = (nowMs - multiDownMs).coerceAtLeast(1L)
                            scrollEmitter.feed(
                                dx = centroid.x - multiStartCentroid.x,
                                dy = centroid.y - multiStartCentroid.y,
                                dtMs = dtMs,
                                sendWheel = callbacks::sendWheel,
                            )
                            prevScrollMs = nowMs
                        }
                        prevCentroid = centroid
                        prevSpan = span
                    }
                }
                DirectGesture.TwoPinch -> {
                    callbacks.onLocalPinchPan(centroid, prevCentroid, span, prevSpan)
                    prevCentroid = centroid
                    prevSpan = span
                }
                DirectGesture.TwoScroll -> {
                    val prev = prevCentroid
                    if (prev != null) {
                        val dtMs = (nowMs - prevScrollMs).coerceAtLeast(1L)
                        scrollEmitter.feed(
                            dx = centroid.x - prev.x,
                            dy = centroid.y - prev.y,
                            dtMs = dtMs,
                            sendWheel = callbacks::sendWheel,
                        )
                    }
                    prevCentroid = centroid
                    prevSpan = span
                    prevScrollMs = nowMs
                }
                DirectGesture.Three, DirectGesture.Done -> {}
            }
            return false
        }

        // Single finger remaining
        val pos = pressed[0]
        when (mode) {
            DirectGesture.Pending -> {
                val effectiveSlop = if (isMultiTapCandidate) touchSlop * 1.75f else touchSlop
                if ((pos - startPos).getDistance() > effectiveSlop) {
                    mode = DirectGesture.Pan
                    isMultiTapCandidate = false
                    lastTapAnchorPos = null
                    prevSinglePos = pos
                    callbacks.onLocalPan(pos.x - startPos.x, pos.y - startPos.y)
                }
            }
            DirectGesture.Pan -> {
                val dx = pos.x - prevSinglePos.x
                val dy = pos.y - prevSinglePos.y
                prevSinglePos = pos
                if (dx != 0f || dy != 0f) {
                    callbacks.onLocalPan(dx, dy)
                }
            }
            DirectGesture.Hold -> {
                if ((pos - startPos).getDistance() >= holdDragSlopPx) {
                    mode = DirectGesture.Drag
                    callbacks.onHoldCleared()
                    callbacks.onMouseTo(startPos)
                    callbacks.sendMouseButton(0, true)
                    leftButtonDown = true
                    callbacks.onDragHaptic()
                    lastDragPos = pos
                    callbacks.onMouseTo(pos)
                    callbacks.onDragStarted(pos)
                }
            }
            DirectGesture.Drag -> {
                if (pos != lastDragPos) {
                    lastDragPos = pos
                    callbacks.onMouseTo(pos)
                    callbacks.onDragMoved(pos)
                }
            }
            DirectGesture.TwoPending, DirectGesture.Three -> {
                // Wait for remaining finger to lift so tap gesture completes cleanly.
            }
            DirectGesture.TwoPinch -> {
                mode = DirectGesture.Done
            }
            DirectGesture.TwoScroll -> {
                scrollEmitter.emitFling(nowMs - prevScrollMs, callbacks::onTwoFingerScrollFling)
                mode = DirectGesture.Done
            }
            DirectGesture.Done -> {}
        }
        return false
    }

    private fun finishOnAllUp(upMs: Long) {
        when (mode) {
            DirectGesture.Pending -> {
                lastTapAnchorPos = tapTargetPos
                lastTapUpMs = upMs
                callbacks.onRipple(tapTargetPos, isRight = false)
                callbacks.onMouseTo(tapTargetPos)
                callbacks.sendMouseButton(0, true)
                callbacks.sendMouseButton(0, false)
                callbacks.onReleaseModifiers()
            }
            DirectGesture.Pan -> {
                lastTapAnchorPos = null
                // Local canvas pan only; no remote click.
            }
            DirectGesture.Drag -> {
                lastTapAnchorPos = null
                if (leftButtonDown) {
                    callbacks.onMouseTo(lastDragPos)
                    callbacks.sendMouseButton(0, false)
                    leftButtonDown = false
                    callbacks.onDragEnded()
                    callbacks.onReleaseModifiers()
                }
            }
            DirectGesture.Hold -> {
                lastTapAnchorPos = null
                callbacks.onHoldCleared()
                callbacks.onRipple(startPos, isRight = true)
                callbacks.onMouseTo(startPos)
                callbacks.sendMouseButton(1, true)
                callbacks.sendMouseButton(1, false)
                callbacks.onReleaseModifiers()
            }
            DirectGesture.TwoPending -> {
                lastTapAnchorPos = null
                if (upMs - multiDownMs <= twoFingerTapMaxMs) {
                    callbacks.onHoldBuzz()
                    callbacks.onRipple(multiStartCentroid, isRight = true)
                    callbacks.onMouseTo(multiStartCentroid)
                    callbacks.sendMouseButton(1, true)
                    callbacks.sendMouseButton(1, false)
                    callbacks.onReleaseModifiers()
                }
            }
            DirectGesture.Three -> {
                lastTapAnchorPos = null
                if (upMs - multiDownMs <= threeFingerTapMaxMs) {
                    callbacks.onThreeFingerHaptic()
                    callbacks.onToggleKeyboard()
                }
            }
            DirectGesture.TwoScroll -> {
                lastTapAnchorPos = null
                scrollEmitter.emitFling(upMs - prevScrollMs, callbacks::onTwoFingerScrollFling)
            }
            DirectGesture.TwoPinch, DirectGesture.Done -> {
                lastTapAnchorPos = null
            }
        }
        isMultiTapCandidate = false
        mode = DirectGesture.Done
    }

    fun onGestureFinally() {
        val aborted = mode != DirectGesture.Done
        clearHoldIfArmed()
        releaseDragIfHeld()
        isMultiTapCandidate = false
        if (aborted) {
            lastTapAnchorPos = null
        }
        mode = DirectGesture.Done
    }

    private fun clearHoldIfArmed() {
        if (mode == DirectGesture.Hold) {
            callbacks.onHoldCleared()
        }
    }

    private fun releaseDragIfHeld() {
        if (leftButtonDown) {
            callbacks.sendMouseButton(0, false)
            leftButtonDown = false
            callbacks.onDragEnded()
        }
    }
}

private class TwoFingerScrollEmitter(
    private val densityScale: Float,
) {
    private var scrollAccumX = 0f
    private var scrollAccumY = 0f
    private var velX = 0f
    private var velY = 0f

    fun reset() {
        scrollAccumX = 0f
        scrollAccumY = 0f
        velX = 0f
        velY = 0f
    }

    fun feed(
        dx: Float,
        dy: Float,
        dtMs: Long = 16L,
        sendWheel: (delta: Int, horizontal: Boolean) -> Unit,
    ) {
        var effDx = dx
        var effDy = dy
        if (abs(effDy) >= abs(effDx) * 1.5f) {
            effDx = 0f
        } else if (abs(effDx) >= abs(effDy) * 1.5f) {
            effDy = 0f
        }
        val scale = densityScale.coerceAtLeast(0.01f)
        val unitsPerDp = 4.5f
        val dUnitsY = (effDy / scale) * unitsPerDp
        val dUnitsX = (-effDx / scale) * unitsPerDp
        scrollAccumY += dUnitsY
        scrollAccumX += dUnitsX
        if (dtMs in 1L..120L) {
            val instVx = dUnitsX * 1000f / dtMs.toFloat()
            val instVy = dUnitsY * 1000f / dtMs.toFloat()
            velX = velX * 0.45f + instVx * 0.55f
            velY = velY * 0.45f + instVy * 0.55f
        } else {
            velX = 0f
            velY = 0f
        }
        if (abs(scrollAccumY) >= 20f) {
            val step = scrollAccumY.toInt()
            scrollAccumY -= step.toFloat()
            sendWheel(step, false)
        }
        if (abs(scrollAccumX) >= 20f) {
            val step = scrollAccumX.toInt()
            scrollAccumX -= step.toFloat()
            sendWheel(step, true)
        }
    }

    fun emitFling(idleMs: Long, onFling: (vxUnitsPerSec: Float, vyUnitsPerSec: Float) -> Unit) {
        val vx = velX
        val vy = velY
        velX = 0f
        velY = 0f
        if (idleMs > 90L) return
        if (abs(vx) >= 160f || abs(vy) >= 160f) {
            onFling(vx.coerceIn(-2600f, 2600f), vy.coerceIn(-2600f, 2600f))
        }
    }
}

private fun centroidOf(points: List<Offset>): Offset {
    var x = 0f
    var y = 0f
    for (p in points) {
        x += p.x
        y += p.y
    }
    return Offset(x / points.size, y / points.size)
}
