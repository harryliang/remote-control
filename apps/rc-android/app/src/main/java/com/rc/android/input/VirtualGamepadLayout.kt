package com.rc.android.input

import android.content.Context
import android.os.Build
import android.os.SystemClock
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import java.util.Locale
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.pow
import kotlin.math.roundToInt
import kotlin.math.roundToLong

enum class HapticStyle(val key: String, val labelZh: String, val labelEn: String) {
    OFF("off", "关", "Off"),
    CRISP("crisp", "清脆", "Crisp"),
    SOFT("soft", "柔和", "Soft"),
    HEAVY("heavy", "厚重", "Heavy"),
    ;

    fun label(isZh: Boolean): String = if (isZh) labelZh else labelEn

    companion object {
        fun fromKey(key: String): HapticStyle =
            entries.firstOrNull { it.key.equals(key, ignoreCase = true) } ?: CRISP
    }
}

enum class HapticRole(val scaleMult: Float, val fallbackMsScale: Float) {
    FACE(1.0f, 1.0f),
    SHOULDER(1.22f, 1.25f),
    THUMB(1.30f, 1.35f),
    STICK_EDGE(0.45f, 0.60f),
}

/**
 * Editable control groups in [com.rc.android.ui.VirtualGamepadOverlay].
 * Each group can be dragged, scaled, or toggled visible independently, with
 * separate saved profiles for portrait and landscape orientations.
 */
enum class GamepadControlId(val key: String, val labelZh: String, val labelEn: String) {
    LEFT_STICK("left_stick", "左摇杆", "Left Stick"),
    RIGHT_STICK("right_stick", "右摇杆", "Right Stick"),
    DPAD("dpad", "十字键", "D-Pad"),
    ABXY("abxy", "ABXY", "ABXY"),
    LEFT_SHOULDERS("left_shoulders", "LT / LB", "LT / LB"),
    RIGHT_SHOULDERS("right_shoulders", "RB / RT", "RB / RT"),
    MENU_KEYS("menu_keys", "BACK / START", "BACK / START"),
    L3("l3", "L3", "L3"),
    R3("r3", "R3", "R3"),
    ;

    fun label(isZh: Boolean): String = if (isZh) labelZh else labelEn

    val isStick: Boolean get() = this == LEFT_STICK || this == RIGHT_STICK

    companion object {
        fun fromKey(key: String): GamepadControlId? = entries.firstOrNull { it.key == key }
    }
}

/**
 * Normalized placement and per-control haptic settings inside the overlay canvas.
 * [x] and [y] represent the control center in `[0f, 1f]` of available width/height.
 */
data class ControlPlacement(
    val x: Float,
    val y: Float,
    val scale: Float = 1f,
    val visible: Boolean = true,
    val hapticStyle: HapticStyle = HapticStyle.CRISP,
    val hapticStrength: Float = 0.60f,
) {
    fun clamped(): ControlPlacement = copy(
        x = x.coerceIn(0.04f, 0.96f),
        y = y.coerceIn(0.06f, 0.94f),
        scale = scale.coerceIn(MIN_SCALE, MAX_SCALE),
        hapticStrength = hapticStrength.coerceIn(0f, 1f),
    )

    companion object {
        const val MIN_SCALE = 0.6f
        const val MAX_SCALE = 1.6f
    }
}

data class VirtualGamepadLayoutConfig(
    val alpha: Float = DEFAULT_ALPHA,
    val haptic: Boolean = true,
    val hapticStrength: Float = DEFAULT_HAPTIC_STRENGTH,
    val rumbleStrength: Float = DEFAULT_RUMBLE_STRENGTH,
    val hapticStyle: HapticStyle = HapticStyle.CRISP,
    val stickEdgeHaptic: Boolean = true,
    val lockTouch: Boolean = false,
    val pureGamepadMode: Boolean = false,
    val controls: Map<GamepadControlId, ControlPlacement>,
) {
    val effectiveLockTouch: Boolean get() = lockTouch || pureGamepadMode

    fun placement(id: GamepadControlId): ControlPlacement =
        controls[id] ?: defaultLandscape().controls.getValue(id)

    fun withControl(id: GamepadControlId, placement: ControlPlacement): VirtualGamepadLayoutConfig =
        copy(controls = controls + (id to placement.clamped()))

    fun withAllButtonHaptics(style: HapticStyle, strength: Float): VirtualGamepadLayoutConfig {
        val clampedStr = strength.coerceIn(0f, 1f)
        val updated = controls.mapValues { (id, p) ->
            if (id.isStick) p else p.copy(hapticStyle = style, hapticStrength = clampedStr)
        }
        return copy(
            controls = updated,
            hapticStyle = style,
            hapticStrength = clampedStr,
            haptic = style != HapticStyle.OFF && clampedStr > 0.01f,
        )
    }

    fun withAlpha(next: Float): VirtualGamepadLayoutConfig =
        copy(alpha = next.coerceIn(MIN_ALPHA, MAX_ALPHA))

    fun withRumbleStrength(next: Float): VirtualGamepadLayoutConfig =
        copy(rumbleStrength = next.coerceIn(0f, 1f))

    fun toJson(): String {
        val sb = StringBuilder()
        sb.append(
            String.format(
                Locale.US,
                "alpha=%.4f;haptic=%d;haptic_str=%.4f;rumble_str=%.4f;haptic_style=%s;stick_edge=%d;lock_touch=%d;pure_gp=%d",
                alpha,
                if (haptic && hapticStrength > 0.01f) 1 else 0,
                hapticStrength,
                rumbleStrength,
                hapticStyle.key,
                if (stickEdgeHaptic) 1 else 0,
                if (lockTouch) 1 else 0,
                if (pureGamepadMode) 1 else 0,
            ),
        )
        for ((id, p) in controls) {
            sb.append(';')
            sb.append(
                String.format(
                    Locale.US,
                    "%s=%.4f,%.4f,%.4f,%d,%s,%.4f",
                    id.key,
                    p.x,
                    p.y,
                    p.scale,
                    if (p.visible) 1 else 0,
                    p.hapticStyle.key,
                    p.hapticStrength,
                ),
            )
        }
        return sb.toString()
    }

    companion object {
        const val MIN_ALPHA = 0.0f
        const val MAX_ALPHA = 1.0f
        const val DEFAULT_ALPHA = 0.85f
        const val DEFAULT_HAPTIC_STRENGTH = 0.60f
        const val DEFAULT_RUMBLE_STRENGTH = 0.80f

        /** Ergonomic thumb-arc layout for landscape / wide screens. */
        fun defaultLandscape(): VirtualGamepadLayoutConfig = VirtualGamepadLayoutConfig(
            alpha = DEFAULT_ALPHA,
            haptic = true,
            hapticStrength = DEFAULT_HAPTIC_STRENGTH,
            rumbleStrength = DEFAULT_RUMBLE_STRENGTH,
            hapticStyle = HapticStyle.CRISP,
            stickEdgeHaptic = true,
            lockTouch = false,
            pureGamepadMode = false,
            controls = mapOf(
                GamepadControlId.LEFT_SHOULDERS to ControlPlacement(0.11f, 0.24f, 1.0f, true, HapticStyle.HEAVY, 0.75f),
                GamepadControlId.RIGHT_SHOULDERS to ControlPlacement(0.89f, 0.24f, 1.0f, true, HapticStyle.HEAVY, 0.75f),
                GamepadControlId.LEFT_STICK to ControlPlacement(0.11f, 0.74f, 1.0f, true, HapticStyle.CRISP, 0.55f),
                GamepadControlId.DPAD to ControlPlacement(0.27f, 0.78f, 0.95f, true, HapticStyle.CRISP, 0.60f),
                GamepadControlId.RIGHT_STICK to ControlPlacement(0.73f, 0.78f, 0.95f, true, HapticStyle.CRISP, 0.55f),
                GamepadControlId.ABXY to ControlPlacement(0.89f, 0.74f, 1.0f, true, HapticStyle.CRISP, 0.60f),
                GamepadControlId.MENU_KEYS to ControlPlacement(0.50f, 0.90f, 1.0f, true, HapticStyle.SOFT, 0.50f),
                GamepadControlId.L3 to ControlPlacement(0.08f, 0.48f, 0.95f, false, HapticStyle.HEAVY, 0.80f),
                GamepadControlId.R3 to ControlPlacement(0.92f, 0.48f, 0.95f, false, HapticStyle.HEAVY, 0.80f),
            ),
        )

        /** Compact non-overlapping layout for portrait / narrow phones. */
        fun defaultPortrait(): VirtualGamepadLayoutConfig = VirtualGamepadLayoutConfig(
            alpha = DEFAULT_ALPHA,
            haptic = true,
            hapticStrength = DEFAULT_HAPTIC_STRENGTH,
            rumbleStrength = DEFAULT_RUMBLE_STRENGTH,
            hapticStyle = HapticStyle.CRISP,
            stickEdgeHaptic = true,
            lockTouch = false,
            pureGamepadMode = false,
            controls = mapOf(
                GamepadControlId.LEFT_SHOULDERS to ControlPlacement(0.22f, 0.14f, 0.95f, true, HapticStyle.HEAVY, 0.75f),
                GamepadControlId.RIGHT_SHOULDERS to ControlPlacement(0.78f, 0.14f, 0.95f, true, HapticStyle.HEAVY, 0.75f),
                GamepadControlId.MENU_KEYS to ControlPlacement(0.50f, 0.20f, 0.95f, true, HapticStyle.SOFT, 0.50f),
                GamepadControlId.DPAD to ControlPlacement(0.20f, 0.71f, 0.92f, true, HapticStyle.CRISP, 0.60f),
                GamepadControlId.LEFT_STICK to ControlPlacement(0.20f, 0.88f, 1.0f, true, HapticStyle.CRISP, 0.55f),
                GamepadControlId.RIGHT_STICK to ControlPlacement(0.80f, 0.71f, 0.90f, true, HapticStyle.CRISP, 0.55f),
                GamepadControlId.ABXY to ControlPlacement(0.80f, 0.88f, 1.0f, true, HapticStyle.CRISP, 0.60f),
                GamepadControlId.L3 to ControlPlacement(0.45f, 0.74f, 0.90f, false, HapticStyle.HEAVY, 0.80f),
                GamepadControlId.R3 to ControlPlacement(0.55f, 0.74f, 0.90f, false, HapticStyle.HEAVY, 0.80f),
            ),
        )

        fun defaultFor(compact: Boolean): VirtualGamepadLayoutConfig =
            if (compact) defaultPortrait() else defaultLandscape()

        fun fromJson(raw: String?, compact: Boolean): VirtualGamepadLayoutConfig {
            val base = defaultFor(compact)
            if (raw.isNullOrBlank()) return base
            var alpha = base.alpha
            var haptic = base.haptic
            var hapticStrength = base.hapticStrength
            var hasExplicitHapticStrength = false
            var rumbleStrength = base.rumbleStrength
            var hapticStyle = base.hapticStyle
            var stickEdgeHaptic = base.stickEdgeHaptic
            var lockTouch = base.lockTouch
            var pureGamepadMode = base.pureGamepadMode
            val merged = base.controls.toMutableMap()
            for (entry in raw.split(';')) {
                val eq = entry.indexOf('=')
                if (eq <= 0) continue
                val key = entry.substring(0, eq).trim()
                val value = entry.substring(eq + 1).trim()
                when (key) {
                    "alpha" -> value.toFloatOrNull()?.let { alpha = it.coerceIn(MIN_ALPHA, MAX_ALPHA) }
                    "haptic" -> haptic = (value == "1" || value.equals("true", ignoreCase = true))
                    "haptic_str" -> value.toFloatOrNull()?.let {
                        hapticStrength = it.coerceIn(0f, 1f)
                        hasExplicitHapticStrength = true
                    }
                    "rumble_str" -> value.toFloatOrNull()?.let { rumbleStrength = it.coerceIn(0f, 1f) }
                    "haptic_style" -> hapticStyle = HapticStyle.fromKey(value)
                    "stick_edge" -> stickEdgeHaptic = (value == "1" || value.equals("true", ignoreCase = true))
                    "lock_touch" -> lockTouch = (value == "1" || value.equals("true", ignoreCase = true))
                    "pure_gp" -> pureGamepadMode = (value == "1" || value.equals("true", ignoreCase = true))
                    else -> {
                        val id = GamepadControlId.fromKey(key) ?: continue
                        val parts = value.split(',')
                        if (parts.size < 4) continue
                        val fallback = merged.getValue(id)
                        merged[id] = ControlPlacement(
                            x = parts[0].toFloatOrNull() ?: fallback.x,
                            y = parts[1].toFloatOrNull() ?: fallback.y,
                            scale = parts[2].toFloatOrNull() ?: fallback.scale,
                            visible = parts[3] == "1" || parts[3].equals("true", ignoreCase = true),
                            hapticStyle = if (parts.size >= 5) HapticStyle.fromKey(parts[4]) else fallback.hapticStyle,
                            hapticStrength = if (parts.size >= 6) (parts[5].toFloatOrNull() ?: fallback.hapticStrength) else fallback.hapticStrength,
                        ).clamped()
                    }
                }
            }
            if (!hasExplicitHapticStrength && !haptic) {
                hapticStrength = 0f
            }
            return VirtualGamepadLayoutConfig(
                alpha = alpha,
                haptic = haptic && hapticStrength > 0.01f,
                hapticStrength = hapticStrength,
                rumbleStrength = rumbleStrength,
                hapticStyle = hapticStyle,
                stickEdgeHaptic = stickEdgeHaptic,
                lockTouch = lockTouch,
                pureGamepadMode = pureGamepadMode,
                controls = merged,
            )
        }
    }
}

object VirtualGamepadLayoutStore {
    private const val PREFS_NAME = "rc_virtual_gamepad_layout"
    private const val KEY_PORTRAIT = "layout_portrait_v1"
    private const val KEY_LANDSCAPE = "layout_landscape_v1"
    private const val KEY_RUMBLE_STRENGTH = "rumble_strength_v1"

    fun load(context: Context, compact: Boolean): VirtualGamepadLayoutConfig {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val key = if (compact) KEY_PORTRAIT else KEY_LANDSCAPE
        val parsed = VirtualGamepadLayoutConfig.fromJson(prefs.getString(key, null), compact)
        val sharedRumble = if (prefs.contains(KEY_RUMBLE_STRENGTH)) {
            prefs.getFloat(KEY_RUMBLE_STRENGTH, parsed.rumbleStrength).coerceIn(0f, 1f)
        } else {
            parsed.rumbleStrength
        }
        VirtualGamepadHaptics.setRumbleStrength(sharedRumble)
        return parsed.copy(rumbleStrength = sharedRumble)
    }

    fun save(context: Context, compact: Boolean, config: VirtualGamepadLayoutConfig) {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val key = if (compact) KEY_PORTRAIT else KEY_LANDSCAPE
        VirtualGamepadHaptics.setRumbleStrength(config.rumbleStrength)
        prefs.edit()
            .putString(key, config.toJson())
            .putFloat(KEY_RUMBLE_STRENGTH, config.rumbleStrength)
            .apply()
    }

    fun loadRumbleStrength(context: Context): Float {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        return prefs.getFloat(KEY_RUMBLE_STRENGTH, VirtualGamepadLayoutConfig.DEFAULT_RUMBLE_STRENGTH)
            .coerceIn(0f, 1f)
    }
}

/**
 * Hardware-adaptive haptic & rumble engine for the virtual gamepad.
 */
object VirtualGamepadHaptics {
    private const val RUMBLE_DURATION_MS = 180L
    @Volatile
    private var rumbleStrength: Float = VirtualGamepadLayoutConfig.DEFAULT_RUMBLE_STRENGTH
    @Volatile
    private var rumbleInitialized = false
    private val rumbleActiveUntilMs = AtomicLong(0L)

    fun setRumbleStrength(strength: Float) {
        rumbleStrength = strength.coerceIn(0f, 1f)
        rumbleInitialized = true
    }

    fun isRumbleActive(): Boolean = SystemClock.elapsedRealtime() < rumbleActiveUntilMs.get()

    private fun getVibrator(context: Context): Vibrator? {
        val appCtx = context.applicationContext
        val vib = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val vm = appCtx.getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as? VibratorManager
            vm?.defaultVibrator
        } else {
            @Suppress("DEPRECATION")
            appCtx.getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator
        }
        return if (vib != null && vib.hasVibrator()) vib else null
    }

    fun playKeyHaptic(
        context: Context,
        role: HapticRole,
        strength: Float,
        style: HapticStyle,
        preview: Boolean = false,
    ) {
        if (style == HapticStyle.OFF || strength <= 0.01f) return
        if (!preview && isRumbleActive()) return
        runCatching {
            val vib = getVibrator(context) ?: return
            val effective = (strength * role.scaleMult).coerceIn(0.06f, 1.0f)

            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val desiredPrimitive = when {
                    role == HapticRole.STICK_EDGE -> VibrationEffect.Composition.PRIMITIVE_TICK
                    style == HapticStyle.SOFT -> VibrationEffect.Composition.PRIMITIVE_TICK
                    style == HapticStyle.HEAVY && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S ->
                        VibrationEffect.Composition.PRIMITIVE_THUD
                    else -> VibrationEffect.Composition.PRIMITIVE_CLICK
                }
                val supported = vib.areAllPrimitivesSupported(desiredPrimitive)
                val prim = if (supported) {
                    desiredPrimitive
                } else if (vib.areAllPrimitivesSupported(VibrationEffect.Composition.PRIMITIVE_CLICK)) {
                    VibrationEffect.Composition.PRIMITIVE_CLICK
                } else {
                    -1
                }
                if (prim >= 0) {
                    val effect = VibrationEffect.startComposition()
                        .addPrimitive(prim, effective)
                        .compose()
                    vib.vibrate(effect)
                    return
                }
            }

            val baseMs = when (style) {
                HapticStyle.OFF -> 0f
                HapticStyle.CRISP -> 10f
                HapticStyle.SOFT -> 7f
                HapticStyle.HEAVY -> 20f
            }
            if (vib.hasAmplitudeControl()) {
                val ms = (baseMs * role.fallbackMsScale).roundToInt().coerceIn(5, 28).toLong()
                val amp = (effective * 255f).roundToInt().coerceIn(1, 255)
                vib.vibrate(VibrationEffect.createOneShot(ms, amp))
            } else {
                val ms = (baseMs * role.fallbackMsScale * (0.5f + effective))
                    .roundToInt()
                    .coerceIn(8, 36)
                    .toLong()
                vib.vibrate(VibrationEffect.createOneShot(ms, VibrationEffect.DEFAULT_AMPLITUDE))
            }
        }
    }

    fun playRumblePreview(context: Context, strength: Float) {
        if (strength <= 0.01f) return
        runCatching {
            val vib = getVibrator(context) ?: return
            val amp = (strength.pow(0.85f) * 235f).roundToInt().coerceIn(1, 255)
            if (vib.hasAmplitudeControl()) {
                vib.vibrate(VibrationEffect.createOneShot(85L, amp))
            } else {
                val ms = (45L + (strength * 75f).roundToLong()).coerceIn(40L, 120L)
                vib.vibrate(VibrationEffect.createOneShot(ms, VibrationEffect.DEFAULT_AMPLITUDE))
            }
        }
    }

    fun playGameRumble(context: Context, largeMotor: Int, smallMotor: Int) {
        if (!rumbleInitialized) {
            rumbleStrength = VirtualGamepadLayoutStore.loadRumbleStrength(context)
            rumbleInitialized = true
        }
        val scale = rumbleStrength
        val large = largeMotor.coerceIn(0, 255)
        val small = smallMotor.coerceIn(0, 255)
        runCatching {
            val vib = getVibrator(context) ?: return
            if (scale <= 0.01f || (large == 0 && small == 0)) {
                rumbleActiveUntilMs.set(0L)
                vib.cancel()
                return
            }
            val peak = maxOf(large, small).toFloat()
            val weighted = large * 0.70f + small * 0.30f
            val norm = ((peak * 0.65f + weighted * 0.35f) / 255f).coerceIn(0f, 1f)
            val shaped = (norm.pow(0.85f) * scale).coerceIn(0.04f, 1f)
            rumbleActiveUntilMs.set(SystemClock.elapsedRealtime() + RUMBLE_DURATION_MS)
            if (vib.hasAmplitudeControl()) {
                val amp = (shaped * 255f).roundToInt().coerceIn(1, 255)
                vib.vibrate(VibrationEffect.createOneShot(RUMBLE_DURATION_MS, amp))
            } else {
                val ms = (40L + (shaped * 140f).roundToLong()).coerceIn(35L, RUMBLE_DURATION_MS)
                vib.vibrate(VibrationEffect.createOneShot(ms, VibrationEffect.DEFAULT_AMPLITUDE))
            }
        }
    }
}
