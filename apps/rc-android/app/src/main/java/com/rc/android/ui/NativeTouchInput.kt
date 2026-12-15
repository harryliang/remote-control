package com.rc.android.ui

import android.os.Build
import android.view.InputDevice
import android.view.MotionEvent
import androidx.compose.ui.geometry.Offset

internal interface NativeTouchHoldCallbacks {
    fun onLongPressStart(pos: Offset, totalMs: Long)
    fun onLongPressCancel()
    fun onHoldArmed(pos: Offset)
    fun onHoldCleared()
    fun onRightClick(pos: Offset, normX: Float, normY: Float)
}

/** Original Android pointer IDs can be sparse and their event indices change as fingers lift. */
internal class NativeTouchInput(
    private val schedule: (Runnable) -> Unit,
    private val send: (IntArray) -> Unit,
    private val scheduleDelayed: (Runnable, Long) -> Unit = { _, _ -> },
    private val cancelDelayed: (Runnable) -> Unit = {},
    private val longPressMs: Long = DIRECT_LONG_PRESS_MS,
) {
    private enum class HoldState { Idle, Pending, Armed }

    var holdCallbacks: NativeTouchHoldCallbacks? = null
    var touchSlopPx: Float = 24f
    var holdDragSlopPx: Float = 54f

    private val slots = IntArray(10) { -1 }
    private val lastPosition = IntArray(slots.size)
    private var tracking = false
    private var pending: IntArray? = null
    private var scheduled = false
    private val flush = Runnable {
        scheduled = false
        pending?.let(send)
        pending = null
    }

    private var holdState = HoldState.Idle
    private var holdPointerId = -1
    private var holdStartPos = Offset.Zero
    private var holdNormX = 0f
    private var holdNormY = 0f
    private val holdTimeout = Runnable {
        if (holdState == HoldState.Pending) {
            holdState = HoldState.Armed
            holdCallbacks?.onLongPressCancel()
            holdCallbacks?.onHoldArmed(holdStartPos)
        }
    }

    private fun clearHold() {
        cancelDelayed(holdTimeout)
        when (holdState) {
            HoldState.Pending -> holdCallbacks?.onLongPressCancel()
            HoldState.Armed -> holdCallbacks?.onHoldCleared()
            HoldState.Idle -> Unit
        }
        holdState = HoldState.Idle
        holdPointerId = -1
    }

    internal fun beginHold(pointerId: Int, pos: Offset, norm: Pair<Float, Float>?) {
        clearHold()
        if (holdCallbacks == null || norm == null) return
        holdPointerId = pointerId
        holdStartPos = pos
        holdNormX = norm.first
        holdNormY = norm.second
        holdState = HoldState.Pending
        holdCallbacks?.onLongPressStart(pos, longPressMs)
        scheduleDelayed(holdTimeout, longPressMs)
    }

    internal fun updateHoldMove(pointerId: Int, pos: Offset) {
        if (holdState == HoldState.Idle) return
        if (pointerId != holdPointerId) {
            clearHold()
            return
        }
        val dist = (pos - holdStartPos).getDistance()
        if (holdState == HoldState.Pending && dist > touchSlopPx) {
            clearHold()
        } else if (holdState == HoldState.Armed && dist >= holdDragSlopPx) {
            clearHold()
        }
    }

    internal fun consumeArmedRightClickOnUp(canceled: Boolean): Triple<Offset, Float, Float>? {
        val armed = !canceled && holdState == HoldState.Armed
        val result = if (armed) Triple(holdStartPos, holdNormX, holdNormY) else null
        clearHold()
        return result
    }

    fun cancel() {
        clearHold()
        tracking = false
        pending = null
        if (slots.any { it >= 0 }) send(IntArray(0))
        slots.fill(-1)
    }

    fun motion(event: MotionEvent, map: (Offset, Boolean) -> Pair<Float, Float>?): Boolean {
        val action = event.actionMasked
        if (action == MotionEvent.ACTION_DOWN) {
            cancel()
            tracking = event.isFromSource(InputDevice.SOURCE_TOUCHSCREEN) &&
                event.getToolType(0) == MotionEvent.TOOL_TYPE_FINGER
            if (tracking && event.pointerCount == 1) {
                val pos = Offset(event.getX(0), event.getY(0))
                beginHold(event.getPointerId(0), pos, map(pos, false))
            }
        }
        if (!tracking) return false
        if (action == MotionEvent.ACTION_CANCEL) {
            cancel()
            return true
        }
        val phase = when (action) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> DOWN
            MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP ->
                if (Build.VERSION.SDK_INT >= 33 && event.flags and MotionEvent.FLAG_CANCELED != 0) CANCEL else UP
            MotionEvent.ACTION_MOVE -> MOVE
            else -> return true
        }
        when (action) {
            MotionEvent.ACTION_POINTER_DOWN, MotionEvent.ACTION_POINTER_UP -> clearHold()
            MotionEvent.ACTION_MOVE -> {
                if (event.pointerCount != 1) {
                    clearHold()
                } else if (holdState != HoldState.Idle) {
                    val idx = event.findPointerIndex(holdPointerId)
                    if (idx < 0) clearHold()
                    else updateHoldMove(holdPointerId, Offset(event.getX(idx), event.getY(idx)))
                }
            }
        }
        val rightClick = if (action == MotionEvent.ACTION_UP) {
            consumeArmedRightClickOnUp(phase == CANCEL)
        } else {
            null
        }
        val effectivePhase = if (rightClick != null) CANCEL else phase
        val changed = if (effectivePhase == MOVE) -1 else event.actionIndex
        frame(event.pointerCount, changed, effectivePhase,
            { i -> if (event.getToolType(i) == MotionEvent.TOOL_TYPE_FINGER) event.getPointerId(i) else -1 },
            { i, clamp -> map(Offset(event.getX(i), event.getY(i)), clamp) })
        if (action == MotionEvent.ACTION_UP) tracking = false
        if (rightClick != null) {
            holdCallbacks?.onRightClick(rightClick.first, rightClick.second, rightClick.third)
        }
        return true
    }

    internal fun frame(count: Int, changed: Int, phase: Int, idAt: (Int) -> Int,
                       map: (Int, Boolean) -> Pair<Float, Float>?) {
        val words = IntArray(count.coerceAtMost(slots.size) * 4)
        var n = 0
        var release = -1
        var finalMove = -1
        var transition = false
        for (i in 0 until count) {
            val id = idAt(i)
            if (id < 0) continue
            val step = if (i == changed) phase else MOVE
            val xy = map(i, step != DOWN)
            if (xy == null) {
                // A touch that starts on letterboxing is local, not an edge click.
                if (step == DOWN) continue
                if (id in slots) { cancel(); return }
                continue
            }
            var slot = slots.indexOf(id)
            if (step == DOWN && slot < 0) {
                slot = slots.indexOf(-1)
                if (slot >= 0) slots[slot] = id
            }
            if (slot < 0) continue
            val x = (xy.first.coerceIn(0f, 1f) * 65535f).toInt()
            val y = (xy.second.coerceIn(0f, 1f) * 65535f).toInt()
            val position = (x shl 16) or y
            words[n++] = slot
            if (step == UP && lastPosition[slot] != position) finalMove = n
            lastPosition[slot] = position
            words[n++] = step
            words[n++] = x
            words[n++] = y
            if (step != MOVE) transition = true
            if (step == UP || step == CANCEL) release = slot
        }
        if (n == 0) return
        val packet = if (n == words.size) words else words.copyOf(n)
        if (transition) {
            // The host lifts at the last injected point. Android may put the final movement in UP itself.
            pending?.let(send)
            pending = null
            if (finalMove >= 0) send(packet.copyOf().also { it[finalMove] = MOVE })
            send(packet)
        } else {
            pending = packet
            if (!scheduled) { scheduled = true; schedule(flush) }
        }
        if (release >= 0) slots[release] = -1
    }

    private companion object {
        const val DOWN = 1
        const val MOVE = 2
        const val UP = 3
        const val CANCEL = 4
    }
}
