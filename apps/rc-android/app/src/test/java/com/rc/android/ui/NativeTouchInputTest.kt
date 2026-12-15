package com.rc.android.ui

import androidx.compose.ui.geometry.Offset
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class NativeTouchInputTest {
    @Test fun finalMotionPrecedesLiftButNotCancelOrStationaryTap() {
        val sent = mutableListOf<IntArray>()
        val input = NativeTouchInput({}, { sent.add(it) })
        fun frame(phase: Int, x: Float) = input.frame(1, 0, phase, { 7 }) { _, _ -> x to .5f }
        frame(1, .1f)
        frame(3, .9f) // A device can report the final position only in ACTION_UP.
        assertEquals(listOf(1, 2, 3), sent.map { it[1] })
        assertEquals(sent.last()[2], sent[1][2])
        sent.clear()
        frame(1, .2f); frame(3, .2f)
        frame(1, .2f); frame(4, .7f)
        assertEquals(listOf(1, 3, 1, 4), sent.map { it[1] })
    }

    @Test fun slotsSurviveIndexChangesAndOnlyMovesCoalesce() {
        var next: Runnable? = null
        val sent = mutableListOf<IntArray>()
        val input = NativeTouchInput({ next = it }, { sent.add(it) })
        fun frame(ids: List<Int>, changed: Int, phase: Int, x: Float = .5f) =
            input.frame(ids.size, changed, phase, ids::get) { _, _ -> x to .5f }
        frame(listOf(17), 0, 1)
        frame(listOf(17, 3), 1, 1)
        frame(listOf(17, 3), -1, 2, .2f)
        frame(listOf(17, 3), -1, 2, .8f)
        frame(listOf(17, 3), 0, 3, .8f)
        assertEquals(4, sent.size)
        assertEquals((.8f * 65535f).toInt(), sent[2][2])
        assertEquals(listOf(0, 3, 1, 2), sent.last().filterIndexed { i, _ -> i % 4 < 2 })
        frame(listOf(3, 22), 1, 1)
        assertEquals(listOf(1, 2, 0, 1), sent.last().filterIndexed { i, _ -> i % 4 < 2 })
        frame(listOf(3, 22), 1, 4)
        frame(listOf(3), 0, 3)
        assertEquals(listOf(1, 3), sent.last().take(2)) // last up is not cancel-all
        val n = sent.size
        next?.run()
        assertEquals(n, sent.size)

        frame(listOf(3), 0, 1)
        frame(listOf(3), -1, 2)
        input.cancel()
        next?.run()
        assertTrue(sent.last().isEmpty()) // never replay a buffered move after cancel
    }

    @Test fun singleFingerHoldArmsAndTriggersRightClickOnStationaryLift() {
        var timer: Runnable? = null
        val events = mutableListOf<String>()
        val input = NativeTouchInput(
            schedule = {},
            send = {},
            scheduleDelayed = { r, _ -> timer = r },
            cancelDelayed = { if (timer === it) timer = null },
        )
        input.touchSlopPx = 24f
        input.holdDragSlopPx = 54f
        input.holdCallbacks = object : NativeTouchHoldCallbacks {
            override fun onLongPressStart(pos: Offset, totalMs: Long) { events.add("start") }
            override fun onLongPressCancel() { events.add("cancel") }
            override fun onHoldArmed(pos: Offset) { events.add("armed") }
            override fun onHoldCleared() { events.add("cleared") }
            override fun onRightClick(pos: Offset, normX: Float, normY: Float) { events.add("right") }
        }

        input.beginHold(1, Offset(100f, 100f), 0.5f to 0.5f)
        assertNotNull(timer)
        timer!!.run()
        assertEquals(listOf("start", "cancel", "armed"), events)

        // Small jitter within holdDragSlopPx stays armed
        input.updateHoldMove(1, Offset(110f, 108f))
        val rc = input.consumeArmedRightClickOnUp(canceled = false)
        assertNotNull(rc)
        assertEquals(0.5f, rc!!.second, 1e-4f)
        assertEquals(0.5f, rc.third, 1e-4f)
    }

    @Test fun holdCancelsWhenMovingPastSlopBeforeOrAfterArmed() {
        var timer: Runnable? = null
        val events = mutableListOf<String>()
        val input = NativeTouchInput(
            schedule = {},
            send = {},
            scheduleDelayed = { r, _ -> timer = r },
            cancelDelayed = { if (timer === it) timer = null },
        )
        input.touchSlopPx = 24f
        input.holdDragSlopPx = 54f
        input.holdCallbacks = object : NativeTouchHoldCallbacks {
            override fun onLongPressStart(pos: Offset, totalMs: Long) { events.add("start") }
            override fun onLongPressCancel() { events.add("cancel") }
            override fun onHoldArmed(pos: Offset) { events.add("armed") }
            override fun onHoldCleared() { events.add("cleared") }
            override fun onRightClick(pos: Offset, normX: Float, normY: Float) { events.add("right") }
        }

        // Move past touchSlop before timeout cancels pending hold
        input.beginHold(1, Offset(100f, 100f), 0.5f to 0.5f)
        input.updateHoldMove(1, Offset(140f, 100f))
        assertNull(timer)
        assertNull(input.consumeArmedRightClickOnUp(canceled = false))

        // Drag past holdDragSlopPx after armed clears hold so native drag proceeds
        events.clear()
        input.beginHold(2, Offset(100f, 100f), 0.5f to 0.5f)
        timer!!.run()
        input.updateHoldMove(2, Offset(170f, 100f))
        assertTrue(events.contains("cleared"))
        assertNull(input.consumeArmedRightClickOnUp(canceled = false))
    }
}
