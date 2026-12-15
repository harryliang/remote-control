package com.rc.android.ui

import androidx.compose.ui.geometry.Offset
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class TouchGestureLogicTest {

    private class FakeTrackpadHost {
        var cursorX = 0.5f
        var cursorY = 0.5f
        val events = mutableListOf<String>()
        var scheduledToken: Long? = null
        var scheduledDelayMs: Long? = null
        var buzzCount = 0
        var tapDragHapticCount = 0
        var pinchPanCount = 0
        var keyboardToggleCount = 0
        val wheels = mutableListOf<Pair<Int, Boolean>>()

        val callbacks = object : TrackpadCallbacks {
            override fun currentCursor(): Pair<Float, Float> = cursorX to cursorY
            override fun sendMouseMove(nx: Float, ny: Float) {
                events.add("move(%.2f,%.2f)".format(nx, ny))
            }
            override fun sendMouseButton(button: Int, down: Boolean) {
                val b = if (button == 0) "L" else "R"
                events.add("$b:${if (down) "down" else "up"}")
            }
            override fun applyTrackpadDelta(dx: Float, dy: Float, dtMs: Float, forceSend: Boolean) {
                cursorX = (cursorX + dx / 1000f).coerceIn(0f, 1f)
                cursorY = (cursorY + dy / 1000f).coerceIn(0f, 1f)
                events.add("delta(%.1f,%.1f,force=$forceSend)".format(dx, dy))
            }
            override fun onLocalPinchPan(centroid: Offset, prevCentroid: Offset?, span: Float, prevSpan: Float) {
                pinchPanCount++
            }
            override fun sendWheel(delta: Int, horizontal: Boolean) {
                wheels.add(delta to horizontal)
            }
            override fun onTapDragArmedHaptic() {
                tapDragHapticCount++
            }
            override fun onLongPressRightBuzz() {
                buzzCount++
            }
            override fun onRightClickHaptic() {
                events.add("rHaptic")
            }
            override fun onThreeFingerHaptic() {}
            override fun onRippleAtCursor(isRight: Boolean) {
                events.add(if (isRight) "rippleR" else "rippleL")
            }
            override fun onReleaseModifiers() {
                events.add("relMod")
            }
            override fun onToggleKeyboard() {
                keyboardToggleCount++
            }
            override fun schedulePendingTapFlush(token: Long, delayMs: Long) {
                scheduledToken = token
                scheduledDelayMs = delayMs
            }
            override fun cancelPendingTapFlush() {
                scheduledToken = null
                scheduledDelayMs = null
            }
        }

        fun newController(
            touchSlop: Float = 24f,
            densityScale: Float = 1f,
        ): TrackpadGestureController = TrackpadGestureController(
            touchSlop = touchSlop,
            dragMicroSlopPx = 18f,
            doubleTapMaxDistPx = 120f,
            pinchSlopPx = 54f,
            callbacks = callbacks,
            densityScale = densityScale,
        )
    }

    private class FakeDirectHost {
        val events = mutableListOf<String>()
        var holdArmed = false
        var dragActive = false
        var dragHapticCount = 0
        var buzzCount = 0
        var pinchPanCount = 0
        var keyboardToggleCount = 0
        val panDeltas = mutableListOf<Pair<Float, Float>>()
        val wheels = mutableListOf<Pair<Int, Boolean>>()
        val flings = mutableListOf<Pair<Float, Float>>()

        val callbacks = object : DirectCallbacks {
            override fun onMouseTo(pos: Offset) {
                events.add("to(${pos.x.toInt()},${pos.y.toInt()})")
            }
            override fun sendMouseButton(button: Int, down: Boolean) {
                val b = if (button == 0) "L" else "R"
                events.add("$b:${if (down) "down" else "up"}")
            }
            override fun onLocalPan(dx: Float, dy: Float) {
                panDeltas.add(dx to dy)
            }
            override fun onLocalPinchPan(centroid: Offset, prevCentroid: Offset?, span: Float, prevSpan: Float) {
                pinchPanCount++
            }
            override fun sendWheel(delta: Int, horizontal: Boolean) {
                wheels.add(delta to horizontal)
                events.add("wheel($delta,${if (horizontal) "H" else "V"})")
            }
            override fun onTwoFingerScrollFling(vxUnitsPerSec: Float, vyUnitsPerSec: Float) {
                flings.add(vxUnitsPerSec to vyUnitsPerSec)
            }
            override fun onHoldArmed(pos: Offset) {
                holdArmed = true
            }
            override fun onHoldCleared() {
                holdArmed = false
            }
            override fun onDragHaptic() {
                dragHapticCount++
            }
            override fun onDragStarted(pos: Offset) {
                dragActive = true
                events.add("dragStart")
            }
            override fun onDragMoved(pos: Offset) {
                events.add("dragMove")
            }
            override fun onDragEnded() {
                dragActive = false
                events.add("dragEnd")
            }
            override fun onHoldBuzz() {
                buzzCount++
            }
            override fun onThreeFingerHaptic() {}
            override fun onRipple(pos: Offset, isRight: Boolean) {
                events.add(if (isRight) "rippleR" else "rippleL")
            }
            override fun onReleaseModifiers() {
                events.add("relMod")
            }
            override fun onToggleKeyboard() {
                keyboardToggleCount++
            }
        }

        fun newController(
            touchSlop: Float = 24f,
            densityScale: Float = 1f,
        ): DirectGestureController = DirectGestureController(
            touchSlop = touchSlop,
            pinchSlopPx = 54f,
            callbacks = callbacks,
            densityScale = densityScale,
        )
    }

    @Test
    fun threeFingerTapTogglesKeyboardOnceInBothModes() {
        val points = listOf(Offset(50f, 40f), Offset(90f, 50f), Offset(140f, 40f))
        val pad = FakeTrackpadHost()
        val direct = FakeDirectHost()
        val trackpad = pad.newController()
        val touch = direct.newController()
        trackpad.onFirstDown(points.first(), 10L)
        touch.onFirstDown(points.first(), 10L)
        trackpad.onPointerUpdate(points, 40L)
        touch.onPointerUpdate(points, 40L)
        trackpad.onPointerUpdate(emptyList(), 90L)
        touch.onPointerUpdate(emptyList(), 90L)
        assertEquals(1, pad.keyboardToggleCount)
        assertEquals(1, direct.keyboardToggleCount)
        assertTrue(pad.wheels.isEmpty() && direct.wheels.isEmpty())
    }

    @Test
    fun trackpadSingleTapFlushesAfter190ms() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 140L))
        // Not sent yet — waiting for potential tap-2
        assertEquals(listOf("rippleL"), host.events)
        assertTrue(ctrl.hasPendingTap())
        assertEquals(TRACKPAD_DOUBLE_TAP_WINDOW_MS, host.scheduledDelayMs)

        ctrl.onPendingTapTimeout(host.scheduledToken!!)
        assertFalse(ctrl.hasPendingTap())
        assertEquals(listOf("rippleL", "move(0.50,0.50)", "L:down", "L:up", "relMod"), host.events)
    }

    @Test
    fun trackpadFarTouchImmediatelyFlushesPendingTap() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        ctrl.onPointerUpdate(emptyList(), 140L)
        assertTrue(ctrl.hasPendingTap())

        // Touch down 300px away within 190ms: flushes tap-1 immediately and starts a fresh Pending
        ctrl.onFirstDown(Offset(800f, 500f), 200L)
        assertFalse(ctrl.hasPendingTap())
        assertEquals(PadGesture.Pending, ctrl.mode)
        assertFalse(ctrl.leftButtonDown)
        assertEquals(listOf("rippleL", "move(0.50,0.50)", "L:down", "L:up", "relMod"), host.events)
    }

    @Test
    fun trackpadDoubleTapLiftFiresCleanDoubleClickOnLift() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        // Tap 1: down & up (held back)
        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        ctrl.onPointerUpdate(emptyList(), 140L)
        assertEquals(listOf("rippleL"), host.events)

        // Tap 2 down within 190ms: sends ONLY the 1st LeftDown (no double-click yet)
        ctrl.onFirstDown(Offset(506f, 502f), 240L)
        assertEquals(PadGesture.TapDragArmed, ctrl.mode)
        assertTrue(ctrl.leftButtonDown)
        assertNull(ctrl.longPressRemainingMs(240L))
        assertEquals(1, host.tapDragHapticCount)
        assertEquals(listOf("rippleL", "move(0.50,0.50)", "L:down"), host.events)

        // Tap 2 lifts quickly without moving past dragMicroSlopPx -> completes double-click ON LIFT
        assertTrue(ctrl.onPointerUpdate(emptyList(), 310L))
        assertFalse(ctrl.leftButtonDown)
        assertEquals(
            listOf(
                "rippleL",
                "move(0.50,0.50)",
                "L:down",
                "L:up",
                "rippleL",
                "move(0.50,0.50)",
                "L:down",
                "L:up",
                "relMod",
            ),
            host.events,
        )
    }

    @Test
    fun trackpadDoubleTapAndHoldDragNeverSendsDoubleClick() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        // Tap 1
        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        ctrl.onPointerUpdate(emptyList(), 140L)

        // Tap 2 down -> immediately holds LeftDown (single press, NO click 1 was ever sent)
        ctrl.onFirstDown(Offset(504f, 502f), 250L)
        assertEquals(PadGesture.TapDragArmed, ctrl.mode)
        assertTrue(ctrl.leftButtonDown)

        // Small wobble inside dragMicroSlopPx (18px) stays TapDragArmed
        ctrl.onPointerUpdate(listOf(Offset(510f, 502f)), 270L)
        assertEquals(PadGesture.TapDragArmed, ctrl.mode)

        // Move past 18px -> enters Dragging smoothly
        ctrl.onPointerUpdate(listOf(Offset(540f, 502f)), 300L)
        assertEquals(PadGesture.Dragging, ctrl.mode)
        ctrl.onPointerUpdate(listOf(Offset(620f, 520f)), 350L)

        // Lift -> releases LeftUp only (ZERO double-click!)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 420L))
        assertFalse(ctrl.leftButtonDown)
        assertEquals(1, host.events.count { it == "L:down" })
        assertEquals(1, host.events.count { it == "L:up" })
        assertEquals(0, host.events.count { it.startsWith("R:") })
    }

    @Test
    fun trackpadDoubleTapLongStationaryHoldReleasesSinglePress() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        ctrl.onPointerUpdate(emptyList(), 140L)
        ctrl.onFirstDown(Offset(500f, 500f), 240L)

        // Held 400ms (> 260ms) without moving, then lifted -> single LeftUp only, no double-click
        assertTrue(ctrl.onPointerUpdate(emptyList(), 640L))
        assertEquals(1, host.events.count { it == "L:down" })
        assertEquals(1, host.events.count { it == "L:up" })
    }

    @Test
    fun trackpadLongPressIsStrictlyRightClickNeverDrag() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        assertEquals(GESTURE_LONG_PRESS_MS, ctrl.longPressRemainingMs(100L))
        assertEquals(0L, ctrl.longPressRemainingMs(100L + GESTURE_LONG_PRESS_MS))
        ctrl.onLongPressTimeout()

        assertEquals(PadGesture.LongPressed, ctrl.mode)
        assertFalse(ctrl.leftButtonDown)
        assertEquals(1, host.buzzCount)
        assertEquals(
            listOf("rippleR", "move(0.50,0.50)", "R:down", "R:up", "relMod"),
            host.events,
        )

        // Moving finger after long-press must NOT start left-drag or fire again
        ctrl.onPointerUpdate(listOf(Offset(620f, 560f)), 500L)
        assertEquals(PadGesture.LongPressed, ctrl.mode)
        assertFalse(ctrl.leftButtonDown)
        assertEquals(0, host.events.count { it.startsWith("L:") })

        // Lifting must NOT fire a duplicate right-click
        assertTrue(ctrl.onPointerUpdate(emptyList(), 550L))
        assertEquals(
            listOf("rippleR", "move(0.50,0.50)", "R:down", "R:up", "relMod"),
            host.events,
        )
    }

    @Test
    fun trackpadLongPressCancelledBySecondFinger() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        // Second finger lands before long-press fires -> 2-finger scroll, NO right-click
        ctrl.onPointerUpdate(listOf(Offset(500f, 500f), Offset(600f, 500f)), 200L)
        assertEquals(PadGesture.TwoPending, ctrl.mode)
        assertNull(ctrl.longPressRemainingMs(200L))
        ctrl.onPointerUpdate(listOf(Offset(500f, 600f), Offset(600f, 600f)), 260L)
        assertEquals(PadGesture.TwoScroll, ctrl.mode)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 320L))
        assertEquals(0, host.events.count { it.startsWith("R:") })
        assertTrue(host.wheels.isNotEmpty())
        assertEquals(0, host.pinchPanCount)
    }

    @Test
    fun trackpadTwoFingerTapFiresRightClick() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(500f, 500f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(500f, 500f), Offset(600f, 500f)), 110L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 180L))

        assertEquals(
            listOf("rHaptic", "rippleR", "move(0.50,0.50)", "R:down", "R:up", "relMod"),
            host.events,
        )
        assertTrue(host.wheels.isEmpty())
    }

    @Test
    fun trackpadTwoFingerParallelSwipeUpScrollsDown() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController(touchSlop = 24f, densityScale = 3f)

        ctrl.onFirstDown(Offset(400f, 500f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(400f, 500f), Offset(520f, 500f)), 110L)
        assertEquals(PadGesture.TwoPending, ctrl.mode)

        // Parallel swipe UP by 60px (= 20dp -> -90 wheel units)
        ctrl.onPointerUpdate(listOf(Offset(400f, 440f), Offset(520f, 440f)), 140L)
        assertEquals(PadGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(host.wheels.isNotEmpty())
        assertTrue(host.wheels.all { (delta, horizontal) -> delta < 0 && !horizontal })

        // Continue swiping UP
        val prevCount = host.wheels.size
        ctrl.onPointerUpdate(listOf(Offset(400f, 380f), Offset(520f, 380f)), 170L)
        assertTrue(host.wheels.size > prevCount)
        assertTrue(host.wheels.all { (delta, horizontal) -> delta < 0 && !horizontal })

        // One finger lifts -> Done cleanly
        assertFalse(ctrl.onPointerUpdate(listOf(Offset(400f, 380f)), 190L))
        assertEquals(PadGesture.Done, ctrl.mode)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 210L))
        assertEquals(0, host.pinchPanCount)
    }

    @Test
    fun trackpadTwoFingerParallelSwipeLeftScrollsRight() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController(touchSlop = 24f, densityScale = 3f)

        ctrl.onFirstDown(Offset(500f, 400f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(500f, 400f), Offset(500f, 520f)), 110L)
        ctrl.onPointerUpdate(listOf(Offset(440f, 400f), Offset(440f, 520f)), 140L)

        assertEquals(PadGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(host.wheels.isNotEmpty())
        assertTrue(host.wheels.all { (delta, horizontal) -> delta > 0 && horizontal })
        assertTrue(ctrl.onPointerUpdate(emptyList(), 180L))
    }

    @Test
    fun trackpadTwoFingerPinchSpreadEntersPinchWithoutWheel() {
        val host = FakeTrackpadHost()
        val ctrl = host.newController(touchSlop = 24f, densityScale = 3f)

        ctrl.onFirstDown(Offset(400f, 500f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(400f, 500f), Offset(520f, 500f)), 110L)
        ctrl.onPointerUpdate(listOf(Offset(350f, 500f), Offset(570f, 500f)), 150L)

        assertEquals(PadGesture.TwoPinchLocal, ctrl.mode)
        assertTrue(host.pinchPanCount > 0)
        assertTrue(host.wheels.isEmpty())
        assertTrue(ctrl.onPointerUpdate(emptyList(), 200L))
    }

    @Test
    fun trackpadThumbAnchoredPinchEntersPinchWithoutWheel() {
        val host = FakeTrackpadHost()
        // 1px == 1dp, touchSlop = 8dp, twoDecisionSlop = 12dp
        val ctrl = host.newController(touchSlop = 8f, densityScale = 1f)

        ctrl.onFirstDown(Offset(100f, 100f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(160f, 100f)), 110L)
        assertEquals(PadGesture.TwoPending, ctrl.mode)

        // Finger 0 stationary (thumb), finger 1 slides out by +20dp (spanDiff = 20, moveDist = 10)
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(180f, 100f)), 150L)
        assertEquals(PadGesture.TwoPinchLocal, ctrl.mode)
        assertTrue(host.pinchPanCount > 0)
        assertTrue(host.wheels.isEmpty())

        // Once locked into TwoPinchLocal, moving in parallel must NOT switch to TwoScroll
        ctrl.onPointerUpdate(listOf(Offset(100f, 140f), Offset(180f, 140f)), 190L)
        assertEquals(PadGesture.TwoPinchLocal, ctrl.mode)
        assertTrue(host.wheels.isEmpty())
        assertTrue(ctrl.onPointerUpdate(emptyList(), 220L))
    }

    @Test
    fun trackpadSloppyParallelScrollEntersScrollWithoutPinch() {
        val host = FakeTrackpadHost()
        // 1px == 1dp, touchSlop = 8dp, twoDecisionSlop = 12dp
        val ctrl = host.newController(touchSlop = 8f, densityScale = 1f)

        ctrl.onFirstDown(Offset(100f, 100f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(100f, 160f)), 110L)
        assertEquals(PadGesture.TwoPending, ctrl.mode)

        // Sloppy parallel scroll: finger 0 moves +14dp, finger 1 moves +17dp (moveDist = 15.5, spanDiff = 3)
        ctrl.onPointerUpdate(listOf(Offset(100f, 114f), Offset(100f, 177f)), 150L)
        assertEquals(PadGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(host.wheels.isNotEmpty())
        assertTrue(host.wheels.all { (delta, horizontal) -> delta > 0 && !horizontal })

        // Once locked into TwoScroll, spreading fingers must NOT switch to pinch
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(100f, 220f)), 190L)
        assertEquals(PadGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 220L))
    }

    @Test
    fun directTapFiresLeftClickAtPosition() {
        val host = FakeDirectHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(320f, 440f), 100L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 160L))
        assertEquals(listOf("rippleL", "to(320,440)", "L:down", "L:up", "relMod"), host.events)
    }

    @Test
    fun directSingleFingerSwipeAlwaysPansCanvasWithoutClicking() {
        val host = FakeDirectHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(300f, 400f), 100L)
        // Direct swipe past touchSlop -> Pan (never left-drag, even without zoom)
        ctrl.onPointerUpdate(listOf(Offset(340f, 410f)), 120L)
        assertEquals(DirectGesture.Pan, ctrl.mode)
        assertFalse(ctrl.leftButtonDown)
        assertTrue(host.events.isEmpty())
        assertEquals(listOf(40f to 10f), host.panDeltas)

        ctrl.onPointerUpdate(listOf(Offset(390f, 430f)), 150L)
        assertEquals(listOf(40f to 10f, 50f to 20f), host.panDeltas)

        assertTrue(ctrl.onPointerUpdate(emptyList(), 180L))
        assertTrue(host.events.isEmpty())
    }

    @Test
    fun directLongPressLiftInside18dpDeadzoneFiresRightClick() {
        val host = FakeDirectHost()
        val ctrl = host.newController(densityScale = 1f)

        ctrl.onFirstDown(Offset(300f, 400f), 100L)
        assertEquals(DIRECT_LONG_PRESS_MS, ctrl.longPressRemainingMs(100L))
        ctrl.onLongPressTimeout()
        assertEquals(DirectGesture.Hold, ctrl.mode)
        assertEquals(1, host.buzzCount)
        assertTrue(host.holdArmed)
        assertFalse(ctrl.leftButtonDown)

        // Small thumb wobble (< 18dp deadzone) must NOT trigger left-drag
        ctrl.onPointerUpdate(listOf(Offset(312f, 405f)), 380L)
        assertEquals(DirectGesture.Hold, ctrl.mode)
        assertFalse(ctrl.leftButtonDown)

        // Lifting fires right-click cleanly at original press point
        assertTrue(ctrl.onPointerUpdate(emptyList(), 400L))
        assertFalse(host.holdArmed)
        assertEquals(listOf("rippleR", "to(300,400)", "R:down", "R:up", "relMod"), host.events)
    }

    @Test
    fun directLongPressThenDragPast18dpSelectsTextWithLeftButton() {
        val host = FakeDirectHost()
        val ctrl = host.newController(densityScale = 1f)

        ctrl.onFirstDown(Offset(300f, 400f), 100L)
        ctrl.onLongPressTimeout()
        assertEquals(DirectGesture.Hold, ctrl.mode)
        assertTrue(host.holdArmed)

        // Pull >= 18dp -> transitions cleanly into left-button drag anchored at startPos (300, 400)
        ctrl.onPointerUpdate(listOf(Offset(325f, 400f)), 380L)
        assertEquals(DirectGesture.Drag, ctrl.mode)
        assertFalse(host.holdArmed)
        assertTrue(ctrl.leftButtonDown)
        assertTrue(host.dragActive)
        assertEquals(1, host.dragHapticCount)

        ctrl.onPointerUpdate(listOf(Offset(460f, 405f)), 430L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 470L))
        assertFalse(ctrl.leftButtonDown)
        assertFalse(host.dragActive)
        assertEquals(
            listOf(
                "to(300,400)",
                "L:down",
                "to(325,400)",
                "dragStart",
                "to(460,405)",
                "dragMove",
                "to(460,405)",
                "L:up",
                "dragEnd",
                "relMod",
            ),
            host.events,
        )
    }

    @Test
    fun directTwoFingerTapFiresRightClickAtMidpoint() {
        val host = FakeDirectHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(200f, 400f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 400f), Offset(400f, 400f)), 110L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 190L))
        assertEquals(1, host.buzzCount)
        assertEquals(listOf("rippleR", "to(300,400)", "R:down", "R:up", "relMod"), host.events)
        assertTrue(host.wheels.isEmpty())
    }

    @Test
    fun directTwoFingerPinchPansCanvasWithoutClicking() {
        val host = FakeDirectHost()
        val ctrl = host.newController()

        ctrl.onFirstDown(Offset(200f, 400f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 400f), Offset(400f, 400f)), 110L)
        ctrl.onPointerUpdate(listOf(Offset(150f, 400f), Offset(450f, 400f)), 150L)
        assertEquals(DirectGesture.TwoPinch, ctrl.mode)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 200L))
        assertTrue(host.pinchPanCount > 0)
        assertTrue(host.wheels.isEmpty())
        assertTrue(host.events.isEmpty())
    }

    @Test
    fun directTwoFingerParallelSwipeUpScrollsDownAndMovesCursorFirst() {
        val host = FakeDirectHost()
        val ctrl = host.newController(touchSlop = 24f, densityScale = 3f)

        ctrl.onFirstDown(Offset(200f, 400f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 400f), Offset(400f, 400f)), 110L)
        assertEquals(DirectGesture.TwoPending, ctrl.mode)

        // Parallel swipe UP by 60px (= 20dp -> -90 wheel units); midpoint was (300, 400)
        ctrl.onPointerUpdate(listOf(Offset(200f, 340f), Offset(400f, 340f)), 140L)
        assertEquals(DirectGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(host.wheels.isNotEmpty())
        assertTrue(host.wheels.all { (delta, horizontal) -> delta < 0 && !horizontal })
        // Cursor must be moved to initial midpoint ONCE, before the first wheel event
        assertEquals("to(300,400)", host.events.first())
        assertTrue(host.events[1].startsWith("wheel(-"))
        assertEquals(1, host.events.count { it.startsWith("to(") })
        assertEquals(0, host.events.count { it.startsWith("L:") || it.startsWith("R:") })

        // One finger lifts -> transitions cleanly to Done
        assertFalse(ctrl.onPointerUpdate(listOf(Offset(200f, 340f)), 170L))
        assertEquals(DirectGesture.Done, ctrl.mode)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 190L))
    }

    @Test
    fun directTwoFingerParallelSwipeLeftScrollsRight() {
        val host = FakeDirectHost()
        val ctrl = host.newController(touchSlop = 24f, densityScale = 3f)

        ctrl.onFirstDown(Offset(400f, 300f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(400f, 300f), Offset(400f, 420f)), 110L)
        ctrl.onPointerUpdate(listOf(Offset(340f, 300f), Offset(340f, 420f)), 140L)

        assertEquals(DirectGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(host.wheels.isNotEmpty())
        assertTrue(host.wheels.all { (delta, horizontal) -> delta > 0 && horizontal })
        assertEquals("to(400,360)", host.events.first())
        assertTrue(ctrl.onPointerUpdate(emptyList(), 180L))
    }

    @Test
    fun directThumbAnchoredPinchEntersPinchWithoutWheel() {
        val host = FakeDirectHost()
        // 1px == 1dp, touchSlop = 8dp, twoDecisionSlop = 12dp
        val ctrl = host.newController(touchSlop = 8f, densityScale = 1f)

        ctrl.onFirstDown(Offset(100f, 100f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(160f, 100f)), 110L)
        assertEquals(DirectGesture.TwoPending, ctrl.mode)

        // Finger 0 stationary (thumb), finger 1 slides out by +20dp (spanDiff = 20, moveDist = 10)
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(180f, 100f)), 150L)
        assertEquals(DirectGesture.TwoPinch, ctrl.mode)
        assertTrue(host.pinchPanCount > 0)
        assertTrue(host.wheels.isEmpty())
        assertTrue(host.events.isEmpty())

        // Once locked into TwoPinch, moving in parallel must NOT switch to TwoScroll
        ctrl.onPointerUpdate(listOf(Offset(100f, 140f), Offset(180f, 140f)), 190L)
        assertEquals(DirectGesture.TwoPinch, ctrl.mode)
        assertTrue(host.wheels.isEmpty())
        assertTrue(ctrl.onPointerUpdate(emptyList(), 220L))
    }

    @Test
    fun directSloppyParallelScrollEntersScrollWithoutPinch() {
        val host = FakeDirectHost()
        // 1px == 1dp, touchSlop = 8dp, twoDecisionSlop = 12dp
        val ctrl = host.newController(touchSlop = 8f, densityScale = 1f)

        ctrl.onFirstDown(Offset(100f, 100f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(100f, 160f)), 110L)
        assertEquals(DirectGesture.TwoPending, ctrl.mode)

        // Sloppy parallel scroll: finger 0 moves +14dp, finger 1 moves +17dp (moveDist = 15.5, spanDiff = 3)
        ctrl.onPointerUpdate(listOf(Offset(100f, 114f), Offset(100f, 177f)), 150L)
        assertEquals(DirectGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(host.wheels.isNotEmpty())
        assertTrue(host.wheels.all { (delta, horizontal) -> delta > 0 && !horizontal })

        // Once locked into TwoScroll, spreading fingers must NOT switch to pinch
        ctrl.onPointerUpdate(listOf(Offset(100f, 100f), Offset(100f, 220f)), 190L)
        assertEquals(DirectGesture.TwoScroll, ctrl.mode)
        assertEquals(0, host.pinchPanCount)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 220L))
    }

    @Test
    fun directTwoFingerFastScrollEmitsFlingInertia() {
        val host = FakeDirectHost()
        val ctrl = host.newController(touchSlop = 24f, densityScale = 3f)

        ctrl.onFirstDown(Offset(200f, 500f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 500f), Offset(400f, 500f)), 110L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 430f), Offset(400f, 430f)), 130L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 340f), Offset(400f, 340f)), 150L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 165L))

        assertEquals(1, host.flings.size)
        assertTrue(host.flings.first().second < -160f)
    }

    @Test
    fun directTwoFingerPausedScrollDoesNotEmitFling() {
        val host = FakeDirectHost()
        val ctrl = host.newController(touchSlop = 24f, densityScale = 3f)

        ctrl.onFirstDown(Offset(200f, 500f), 100L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 500f), Offset(400f, 500f)), 110L)
        ctrl.onPointerUpdate(listOf(Offset(200f, 430f), Offset(400f, 430f)), 130L)
        // Finger paused for 150ms (> 90ms idle threshold) before lifting
        assertTrue(ctrl.onPointerUpdate(emptyList(), 280L))

        assertTrue(host.flings.isEmpty())
    }

    @Test
    fun directDoubleTapAnchorsCoordinateAndSuppressesMicroJitter() {
        val host = FakeDirectHost()
        val ctrl = host.newController(touchSlop = 8f, densityScale = 1f)

        // Tap 1 at (300, 400)
        ctrl.onFirstDown(Offset(300f, 400f), 100L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 150L))
        ctrl.onGestureFinally()
        assertEquals(listOf("rippleL", "to(300,400)", "L:down", "L:up", "relMod"), host.events)
        host.events.clear()

        // Tap 2 lands 150ms later with 18dp finger drift at (318, 405), plus 12px jitter (> 8px slop, < 14px boosted slop)
        ctrl.onFirstDown(Offset(318f, 405f), 300L)
        ctrl.onPointerUpdate(listOf(Offset(328f, 411f)), 320L)
        assertEquals(DirectGesture.Pending, ctrl.mode)
        assertTrue(host.panDeltas.isEmpty())
        assertTrue(ctrl.onPointerUpdate(emptyList(), 350L))
        ctrl.onGestureFinally()
        // Second click hits the exact anchored coordinate (300, 400) for a clean Windows double-click
        assertEquals(listOf("rippleL", "to(300,400)", "L:down", "L:up", "relMod"), host.events)
    }

    @Test
    fun directTripleTapKeepsSameAnchorAndOutsideWindowResetsAnchor() {
        val host = FakeDirectHost()
        val ctrl = host.newController(touchSlop = 8f, densityScale = 1f)

        // Tap 1 -> Tap 2 -> Tap 3 within 400ms gaps and 44dp radius
        ctrl.onFirstDown(Offset(300f, 400f), 100L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 140L))
        ctrl.onGestureFinally()
        host.events.clear()

        ctrl.onFirstDown(Offset(315f, 408f), 490L) // 350ms after Tap 1 up
        assertTrue(ctrl.onPointerUpdate(emptyList(), 530L))
        ctrl.onGestureFinally()
        assertEquals(listOf("rippleL", "to(300,400)", "L:down", "L:up", "relMod"), host.events)
        host.events.clear()

        ctrl.onFirstDown(Offset(320f, 412f), 730L) // 200ms after Tap 2 up
        assertTrue(ctrl.onPointerUpdate(emptyList(), 770L))
        ctrl.onGestureFinally()
        assertEquals(listOf("rippleL", "to(300,400)", "L:down", "L:up", "relMod"), host.events)
        host.events.clear()

        // Tap 4 after > 400ms uses its own new position
        ctrl.onFirstDown(Offset(315f, 408f), 1200L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 1240L))
        ctrl.onGestureFinally()
        assertEquals(listOf("rippleL", "to(315,408)", "L:down", "L:up", "relMod"), host.events)
    }

    @Test
    fun directAbortedGestureClearsDoubleTapAnchor() {
        val host = FakeDirectHost()
        val ctrl = host.newController(touchSlop = 8f, densityScale = 1f)

        ctrl.onFirstDown(Offset(300f, 400f), 100L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 140L))
        ctrl.onGestureFinally()
        host.events.clear()

        // Aborted mid-gesture (onGestureFinally while still Pending) clears the anchor
        ctrl.onFirstDown(Offset(305f, 402f), 200L)
        ctrl.onGestureFinally()

        // Next tap must use its own coordinate instead of the stale (300, 400) anchor
        ctrl.onFirstDown(Offset(312f, 406f), 260L)
        assertTrue(ctrl.onPointerUpdate(emptyList(), 300L))
        ctrl.onGestureFinally()
        assertEquals(listOf("rippleL", "to(312,406)", "L:down", "L:up", "relMod"), host.events)
    }
}
