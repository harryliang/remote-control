package com.rc.android.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

internal enum class KeyBarModState { Off, Armed, Locked }

internal enum class KbTab { Ime, Pc, Shortcuts }

/** One key on the full PC keyboard. `mod` marks Ctrl/Alt/Shift/Win (sticky). */
internal data class K(
    val label: String,
    val scan: Int,
    val w: Float = 1f,
    val repeat: Boolean = false,
    val mod: Boolean = false,
    val caps: Boolean = false,
    val isLetter: Boolean = false,
    val shiftLabel: String? = null,
)

/** One shortcut button in the P2.3 4-category shortcut panel. */
private data class ScItem(
    val labelZh: String,
    val labelEn: String,
    val subZh: String,
    val subEn: String = subZh,
    val mods: List<Int> = emptyList(),
    val scan: Int,
    val repeat: Boolean = false,
    val danger: Boolean = false,
)

private fun letters(row: String, base: Int) = row.mapIndexed { i, c ->
    K(c.toString(), base + i, isLetter = true, shiftLabel = c.uppercase())
}

private val PcRows: List<List<K>> = listOf(
    listOf(K("Esc", Scan.ESC)) + (1..12).map { K("F$it", Scan.f(it)) } + K("Del", Scan.DELETE, repeat = true),
    listOf(K("`", 0x29, shiftLabel = "~")) +
        "1234567890".mapIndexed { i, c ->
            K(c.toString(), 0x02 + i, shiftLabel = ")!@#$%^&*(".let { s -> s[(i + 1) % 10].toString() })
        } +
        listOf(
            K("-", 0x0C, shiftLabel = "_"),
            K("=", 0x0D, shiftLabel = "+"),
            K("Bksp", Scan.BACKSPACE, w = 1.6f, repeat = true),
        ),
    listOf(K("Tab", Scan.TAB, w = 1.4f)) + letters("qwertyuiop", 0x10) +
        listOf(K("[", 0x1A, shiftLabel = "{"), K("]", 0x1B, shiftLabel = "}"), K("\\", 0x2B, w = 1.2f, shiftLabel = "|")),
    listOf(K("Caps", Scan.CAPS, w = 1.7f, caps = true)) + letters("asdfghjkl", 0x1E) +
        listOf(K(";", 0x27, shiftLabel = ":"), K("'", 0x28, shiftLabel = "\""), K("Enter", Scan.ENTER, w = 1.9f)),
    listOf(K("Shift", Scan.SHIFT, w = 2.4f, mod = true)) + letters("zxcvbnm", 0x2C) +
        listOf(
            K(",", 0x33, shiftLabel = "<"),
            K(".", 0x34, shiftLabel = ">"),
            K("/", 0x35, shiftLabel = "?"),
            K("↑", Scan.UP, w = 1.2f, repeat = true),
            K("Home", Scan.HOME),
        ),
    listOf(
        K("Ctrl", Scan.CTRL, w = 1.4f, mod = true),
        K("Win", Scan.WIN, w = 1.2f, mod = true),
        K("Alt", Scan.ALT, w = 1.2f, mod = true),
        K("Space", Scan.SPACE, w = 6.2f),
        K("←", Scan.LEFT, w = 1.2f, repeat = true),
        K("↓", Scan.DOWN, w = 1.2f, repeat = true),
        K("→", Scan.RIGHT, w = 1.2f, repeat = true),
        K("End", Scan.END),
    ),
)

/** Remote PC keyboard and direct IME controls. */@Composable
internal fun RemoteKeyBar(
    compact: Boolean,
    phoneKeyboardOn: Boolean,
    pcKeyboardOpen: Boolean,
    hasHardwareKeyboard: Boolean,
    modStates: Map<Int, KeyBarModState>,
    onToggleModifier: (Int) -> Unit,
    onKey: (Int) -> Unit,
    onChord: (Int, Int) -> Unit,
    onSendDraft: (text: String, withEnter: Boolean) -> Unit,
    onModifierChordText: (String) -> Unit,
    onDraftFocused: () -> Unit,
    onTogglePhoneKeyboard: () -> Unit,
    onTogglePcKeyboard: () -> Unit,
    modifier: Modifier = Modifier,
    activeTab: KbTab = if (pcKeyboardOpen) KbTab.Pc else KbTab.Ime,
    suspendDirectIme: Boolean = false,
    panelDragModifier: Modifier = Modifier,
    onSendKey: ((Int, Boolean) -> Unit)? = null,
    onCollapse: (() -> Unit)? = null,
    onShowToast: ((String) -> Unit)? = null,
    onModifierDown: ((Int) -> Long)? = null,
    onModifierLongPress: ((Int, Long) -> Boolean)? = null,
    onModifierUp: ((Int, Boolean, Long) -> Unit)? = null,
    macHost: Boolean = false,
) {
    val isZh = !RcL10n.current.isEn
    val context = LocalContext.current
    val haptics = LocalHapticFeedback.current

    val pcH = if (compact) 25.dp else 34.dp
    val gap = if (compact) 4.dp else 5.dp
    val shift = (modStates[Scan.SHIFT] ?: KeyBarModState.Off) != KeyBarModState.Off
    var capsOn by remember { mutableStateOf(false) }
    var kbTab by remember(activeTab) { mutableStateOf(activeTab) }
    var imeView by remember { mutableStateOf<RemoteDirectImeView?>(null) }

    val currentOnKey by rememberUpdatedState(onKey)
    val currentOnChord by rememberUpdatedState(onChord)
    val currentOnToggleModifier by rememberUpdatedState(onToggleModifier)
    val currentOnSendDraft by rememberUpdatedState(onSendDraft)
    val currentOnModifierChordText by rememberUpdatedState(onModifierChordText)
    val currentOnDraftFocused by rememberUpdatedState(onDraftFocused)
    val currentModStates by rememberUpdatedState(modStates)
    val currentOnSendKey by rememberUpdatedState(onSendKey)

    val imeListener = remember {
        object : RemoteDirectImeView.Listener {
            override fun onCommitText(text: String, withEnter: Boolean) {
                currentOnSendDraft(text, withEnter)
            }

            override fun onKey(scan: Int) {
                currentOnKey(scan)
            }

            override fun onModifierChordText(text: String) {
                currentOnModifierChordText(text)
            }

            override fun modifierActive(): Boolean = currentModStates.values.any { it != KeyBarModState.Off }

            override fun onFocused() {
                currentOnDraftFocused()
            }
        }
    }

    val currentSuspendDirectIme by rememberUpdatedState(suspendDirectIme)

    // Show/hide the real Android native IME when on the System IME tab (paused when floating draft pill is focused).
    LaunchedEffect(kbTab, phoneKeyboardOn, pcKeyboardOpen, hasHardwareKeyboard, suspendDirectIme, imeView) {
        val view = imeView ?: return@LaunchedEffect
        if (suspendDirectIme) return@LaunchedEffect
        if (kbTab == KbTab.Ime && !pcKeyboardOpen) {
            if (phoneKeyboardOn) {
                if (hasHardwareKeyboard) {
                    view.requestFocus()
                } else {
                    view.showKeyboard()
                    // Re-assert focus after a short beat in case a closing Draft Pill BasicTextField
                    // just detached and Android IMM was mid-transition.
                    delay(80L)
                    if (!currentSuspendDirectIme && kbTab == KbTab.Ime && !pcKeyboardOpen && phoneKeyboardOn) {
                        view.showKeyboard()
                    }
                }
            } else {
                view.hideKeyboard()
            }
        } else {
            view.hideKeyboard()
        }
    }

    LaunchedEffect(imeView, kbTab, suspendDirectIme) {
        val view = imeView ?: return@LaunchedEffect
        if (suspendDirectIme) return@LaunchedEffect
        if (kbTab == KbTab.Ime && !pcKeyboardOpen && !phoneKeyboardOn) {
            currentOnDraftFocused()
            if (hasHardwareKeyboard) view.requestFocus() else view.showKeyboard()
        }
    }

    // Only hide the Android IME when RemoteKeyBar itself leaves composition (NOT when swapping
    // imeView instances during Draft Pill open/close, which must keep the System IME open).
    DisposableEffect(Unit) {
        onDispose {
            if (!currentSuspendDirectIme) {
                imeView?.hideKeyboard()
            }
            imeView?.clearBuffer()
        }
    }

    /** Sends a real single key, 2-key chord, or 3-key multi-modifier chord to the remote PC. */
    fun fireShortcut(mods: List<Int>, scan: Int) {
        when (mods.size) {
            0 -> currentOnKey(scan)
            1 -> currentOnChord(mods[0], scan)
            else -> {
                val rawSend = currentOnSendKey
                if (rawSend != null) {
                    mods.forEach { rawSend(it, true) }
                    currentOnKey(scan)
                    mods.asReversed().forEach { rawSend(it, false) }
                } else {
                    // Arm leading modifiers via onToggleModifier (sends KeyDown), then fire
                    // onChord(lastMod, scan) which taps the final chord and releases armed mods.
                    val leading = mods.dropLast(1)
                    for (m in leading) {
                        if ((currentModStates[m] ?: KeyBarModState.Off) == KeyBarModState.Off) {
                            currentOnToggleModifier(m)
                        }
                    }
                    currentOnChord(mods.last(), scan)
                }
            }
        }
    }

    fun collapseKeyboard() {
        imeView?.hideKeyboard()
        if (onCollapse != null) {
            onCollapse()
            return
        }
        if (pcKeyboardOpen) onTogglePcKeyboard()
        if (phoneKeyboardOn) onTogglePhoneKeyboard()
        if (kbTab == KbTab.Shortcuts) kbTab = KbTab.Ime
    }

    // Hidden 1dp native IME sink: ONLY mounted in System IME mode when the floating Draft Pill is NOT open,
    // so BasicTextField in the Draft Pill gets 100% exclusive Android IME focus with zero keystroke leakage.
    Box(modifier = modifier) {
        if (kbTab == KbTab.Ime && !suspendDirectIme) {
            AndroidView(
                factory = { ctx ->
                    RemoteDirectImeView(ctx).also {
                        it.listener = imeListener
                        imeView = it
                    }
                },
                update = { view ->
                    view.listener = imeListener
                },
                modifier = Modifier.size(1.dp),
            )
        }

        // 2. Pure PC Full Keyboard (bottom-docked, dedicated top edge drag handle, red-tinted × close at end of Row 0)
        if (kbTab == KbTab.Pc) {
            val shape = RoundedCornerShape(20.dp)
            Column(
                modifier = Modifier
                    .widthIn(max = 740.dp)
                    .fillMaxWidth()
                    .clip(shape)
                    .background(Color(0xEB16171C))
                    .border(0.75.dp, Color(0x29FFFFFF), shape)
                    .pointerInput(Unit) {
                        awaitEachGesture { awaitFirstDown(requireUnconsumed = false).consume() }
                    }
                    .padding(
                        start = if (compact) 8.dp else 6.dp,
                        end = if (compact) 8.dp else 6.dp,
                        top = 2.dp,
                        bottom = if (compact) 5.dp else 7.dp,
                    ),
            ) {
                // Dedicated top edge grab strip: long-press / drag ONLY here to reposition the keyboard
                // so individual keys (repeat Bksp/arrows, sticky modifiers) are never hijacked.
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(16.dp)
                        .then(panelDragModifier),
                    contentAlignment = Alignment.Center,
                ) {
                    Box(
                        modifier = Modifier
                            .width(34.dp)
                            .height(3.dp)
                            .clip(CircleShape)
                            .background(Color(0x40FFFFFF)),
                    )
                }
                Column(
                    modifier = Modifier.fillMaxWidth(),
                    verticalArrangement = Arrangement.spacedBy(gap),
                ) {
                    (if (macHost) MacPcRows else PcRows).forEachIndexed { ri, row ->
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(if (ri == 0) 2.5.dp else 3.5.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            row.forEach { k ->
                                PcKey(
                                    k = k,
                                    height = pcH,
                                    shift = shift,
                                    capsOn = capsOn,
                                    modStates = modStates,
                                    onToggleModifier = onToggleModifier,
                                    onModifierDown = onModifierDown,
                                    onModifierLongPress = onModifierLongPress,
                                    onModifierUp = onModifierUp,
                                    onToggleCaps = {
                                        capsOn = !capsOn
                                        currentOnKey(Scan.CAPS)
                                    },
                                    onKey = currentOnKey,
                                )
                            }
                            if (ri == 0) {
                                Box(
                                    modifier = Modifier
                                        .width(24.dp)
                                        .height(pcH)
                                        .clip(RoundedCornerShape(7.dp))
                                        .background(Color(0x2EFF453A))
                                        .border(0.5.dp, Color(0x4DFF453A), RoundedCornerShape(7.dp))
                                        .clickable { collapseKeyboard() },
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Text(
                                        text = "×",
                                        color = Color(0xFFFF857D),
                                        fontSize = 13.sp,
                                        fontWeight = FontWeight.Bold,
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }

        // 3. P2.7 Clean Symmetric 12-Key Floating Shortcut Card (4×3 portrait, 6×2 landscape)
        if (kbTab == KbTab.Shortcuts) {
            val p27Items = remember {
                listOf(
                    ScItem("复制", "Copy", "Ctrl+C", mods = listOf(Scan.CTRL), scan = 0x2E),
                    ScItem("粘贴", "Paste", "Ctrl+V", mods = listOf(Scan.CTRL), scan = 0x2F),
                    ScItem("撤销", "Undo", "Ctrl+Z", mods = listOf(Scan.CTRL), scan = 0x2C),
                    ScItem("全选", "All", "Ctrl+A", mods = listOf(Scan.CTRL), scan = 0x1E),
                    ScItem("保存", "Save", "Ctrl+S", mods = listOf(Scan.CTRL), scan = 0x1F),
                    ScItem("切窗", "Switch", "Alt+Tab", mods = listOf(Scan.ALT), scan = Scan.TAB),
                    ScItem("桌面", "Desktop", "Win+D", mods = listOf(Scan.WIN), scan = 0x20),
                    ScItem("关窗", "Close", "Alt+F4", mods = listOf(Scan.ALT), scan = Scan.f(4)),
                    ScItem("任务管理", "Task Mgr", "Ctrl+Shift+Esc", mods = listOf(Scan.CTRL, Scan.SHIFT), scan = Scan.ESC),
                    ScItem("截图", "Snip", "Win+Shift+S", mods = listOf(Scan.WIN, Scan.SHIFT), scan = 0x1F),
                    ScItem("锁屏", "Lock", "Win+L", mods = listOf(Scan.WIN), scan = 0x26),
                    ScItem("安全界", "Security", "Ctrl+Alt+Del", mods = listOf(Scan.CTRL, Scan.ALT), scan = Scan.DELETE, danger = true),
                )
            }
            val cols = if (compact) 6 else 4
            val cardShape = RoundedCornerShape(22.dp)
            Column(
                modifier = Modifier
                    .widthIn(max = if (compact) 640.dp else 420.dp)
                    .fillMaxWidth()
                    .clip(cardShape)
                    .background(Color(0xEB16171C))
                    .border(0.75.dp, Color(0x29FFFFFF), cardShape)
                    .pointerInput(Unit) {
                        awaitEachGesture { awaitFirstDown(requireUnconsumed = false).consume() }
                    }
                    .padding(start = 10.dp, end = 10.dp, top = 8.dp, bottom = 10.dp),
                verticalArrangement = Arrangement.spacedBy(if (compact) 5.dp else 7.dp),
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .then(panelDragModifier)
                        .padding(horizontal = 2.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        text = if (isZh) "常用快捷键" else "Shortcuts",
                        color = Color(0x94EBEBF5),
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                    Box(
                        modifier = Modifier
                            .width(28.dp)
                            .height(3.dp)
                            .clip(CircleShape)
                            .background(Color(0x38FFFFFF)),
                    )
                    Box(
                        modifier = Modifier
                            .size(24.dp)
                            .clip(CircleShape)
                            .background(Color(0x1AFFFFFF))
                            .clickable { collapseKeyboard() },
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "×",
                            color = Color(0xC7FFFFFF),
                            fontSize = 13.sp,
                            lineHeight = 13.sp,
                        )
                    }
                }
                p27Items.chunked(cols).forEach { rowItems ->
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(if (compact) 5.dp else 6.dp),
                    ) {
                        rowItems.forEach { item ->
                            val pillShape = RoundedCornerShape(if (compact) 10.dp else 12.dp)
                            Column(
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = if (compact) 34.dp else 40.dp)
                                    .clip(pillShape)
                                    .background(if (item.danger) Color(0x24FF453A) else Color(0x14FFFFFF))
                                    .border(
                                        0.5.dp,
                                        if (item.danger) Color(0x52FF453A) else Color(0x1FFFFFFF),
                                        pillShape,
                                    )
                                    .clickable {
                                        haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        fireShortcut(item.mods, item.scan)
                                        onShowToast?.invoke(
                                            if (isZh) "已发送 ${item.subZh}（${item.labelZh}）"
                                            else "Sent ${item.subEn} (${item.labelEn})",
                                        )
                                    }
                                    .padding(horizontal = 4.dp, vertical = if (compact) 4.dp else 5.dp),
                                horizontalAlignment = Alignment.CenterHorizontally,
                                verticalArrangement = Arrangement.spacedBy(2.dp, Alignment.CenterVertically),
                            ) {
                                Text(
                                    text = if (isZh) item.labelZh else item.labelEn,
                                    color = if (item.danger) Color(0xFFFF6961) else Color.White,
                                    fontSize = 11.5.sp,
                                    lineHeight = 13.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    text = if (isZh) item.subZh else item.subEn,
                                    color = Color(0x85EBEBF5),
                                    fontSize = 9.sp,
                                    lineHeight = 10.sp,
                                    fontFamily = FontFamily.Monospace,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun RowScope.PcKey(
    k: K,
    height: Dp,
    shift: Boolean,
    capsOn: Boolean,
    modStates: Map<Int, KeyBarModState>,
    onToggleModifier: (Int) -> Unit,
    onModifierDown: ((Int) -> Long)?,
    onModifierLongPress: ((Int, Long) -> Boolean)?,
    onModifierUp: ((Int, Boolean, Long) -> Unit)?,
    onToggleCaps: () -> Unit,
    onKey: (Int) -> Unit,
) {
    val st = when {
        k.mod -> modStates[k.scan] ?: KeyBarModState.Off
        k.caps && capsOn -> KeyBarModState.Armed
        else -> KeyBarModState.Off
    }
    val useShiftLabel = if (k.isLetter) (shift xor capsOn) else shift
    val label = if (useShiftLabel && k.shiftLabel != null) k.shiftLabel else k.label
    if (k.mod && onModifierDown != null && onModifierLongPress != null && onModifierUp != null) {
        ModifierKeyCap(
            label = label,
            height = height,
            highlight = st,
            modifier = Modifier.weight(k.w),
            onDown = { onModifierDown(k.scan) },
            onLongPress = { gesture -> onModifierLongPress(k.scan, gesture) },
            onUp = { canceled, gesture -> onModifierUp(k.scan, canceled, gesture) },
        )
    } else {
        KeyCap(label, height, st, k.repeat, Modifier.weight(k.w)) {
            when {
                k.mod -> onToggleModifier(k.scan)
                k.caps -> onToggleCaps()
                else -> onKey(k.scan)
            }
        }
    }
}

/**
 * Modifier key cap (Shift / Ctrl / Alt / Win) supporting:
 * - Short tap (< 350ms): one-shot toggle (or Win Start Menu tap)
 * - Long press (350ms): haptic buzz + sticky lock
 * - Hold + companion key/click: live two-handed chord, released on lift
 */
@Composable
private fun ModifierKeyCap(
    label: String,
    height: Dp,
    highlight: KeyBarModState,
    modifier: Modifier,
    onDown: () -> Long,
    onLongPress: (gesture: Long) -> Boolean,
    onUp: (canceled: Boolean, gesture: Long) -> Unit,
) {
    val haptics = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    val currentOnDown by rememberUpdatedState(onDown)
    val currentOnLongPress by rememberUpdatedState(onLongPress)
    val currentOnUp by rememberUpdatedState(onUp)
    var pressed by remember { mutableStateOf(false) }
    val shape = RoundedCornerShape(7.dp)
    val bg = when {
        highlight == KeyBarModState.Locked -> Color.White
        highlight == KeyBarModState.Armed -> Color(0x47FFFFFF)
        pressed -> Color(0x3DFFFFFF)
        else -> Color(0x1AFFFFFF)
    }
    val borderColor = when {
        highlight == KeyBarModState.Locked -> Color.White
        highlight == KeyBarModState.Armed || pressed -> Color(0x66FFFFFF)
        else -> Color(0x1AFFFFFF)
    }
    val keyFontSp = when {
        height < 30.dp -> if (label.length >= 3) 8.5.sp else 10.sp
        label.length >= 3 -> 9.5.sp
        label.length == 2 -> 10.5.sp
        else -> 12.sp
    }
    Box(
        modifier = modifier
            .height(height)
            .clip(shape)
            .background(bg)
            .border(0.5.dp, borderColor, shape)
            .pointerInput(Unit) {
                awaitEachGesture {
                    awaitFirstDown(requireUnconsumed = false).consume()
                    pressed = true
                    haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    val gesture = currentOnDown()
                    val longPressJob = scope.launch {
                        delay(MODIFIER_LONG_PRESS_MS)
                        if (currentOnLongPress(gesture)) {
                            haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                        }
                    }
                    val up = try {
                        waitForUpOrCancellation()
                    } finally {
                        longPressJob.cancel()
                        pressed = false
                    }
                    currentOnUp(up == null, gesture)
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = if (highlight == KeyBarModState.Locked) Color(0xFF111111) else Color.White,
            fontSize = keyFontSp,
            fontWeight = if (highlight != KeyBarModState.Off) FontWeight.SemiBold else FontWeight.Medium,
            maxLines = 1,
            softWrap = false,
        )
    }
}

/**
 * A key that fires on press like a real keyboard and repeats while held when `repeat` is set.
 * It never takes input focus, so it does not disturb the phone keyboard.
 */
@Composable
private fun KeyCap(
    label: String,
    height: Dp,
    highlight: KeyBarModState,
    repeat: Boolean,
    modifier: Modifier,
    onPress: () -> Unit,
) {
    val haptics = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    val currentOnPress by rememberUpdatedState(onPress)
    var pressed by remember { mutableStateOf(false) }
    val shape = RoundedCornerShape(7.dp)
    val bg = when {
        highlight == KeyBarModState.Locked -> Color.White
        highlight == KeyBarModState.Armed -> Color(0x47FFFFFF)
        pressed -> Color(0x3DFFFFFF)
        else -> Color(0x1AFFFFFF)
    }
    val borderColor = when (highlight) {
        KeyBarModState.Locked -> Color.White
        KeyBarModState.Armed -> Color(0x66FFFFFF)
        KeyBarModState.Off -> Color(0x1AFFFFFF)
    }
    val keyFontSp = when {
        height < 30.dp -> if (label.length >= 3) 8.5.sp else 10.sp
        label.length >= 3 -> 9.5.sp
        label.length == 2 -> 10.5.sp
        else -> 12.sp
    }
    Box(
        modifier = modifier
            .height(height)
            .clip(shape)
            .background(bg)
            .border(0.5.dp, borderColor, shape)
            .pointerInput(repeat) {
                awaitEachGesture {
                    awaitFirstDown(requireUnconsumed = false).consume()
                    pressed = true
                    haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    currentOnPress()
                    var job: Job? = null
                    if (repeat) {
                        job = scope.launch {
                            delay(400L)
                            while (true) {
                                currentOnPress()
                                delay(45L)
                            }
                        }
                    }
                    waitForUpOrCancellation()
                    job?.cancel()
                    pressed = false
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = if (highlight == KeyBarModState.Locked) Color(0xFF111111) else Color.White,
            fontSize = keyFontSp,
            fontWeight = if (highlight != KeyBarModState.Off) FontWeight.SemiBold else FontWeight.Medium,
            maxLines = 1,
            softWrap = false,
        )
    }
}
