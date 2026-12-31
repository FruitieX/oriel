package org.fruitiex.oriel

import android.graphics.Bitmap
import android.hardware.input.InputManager
import android.os.Build
import android.os.CombinedVibration
import android.os.SystemClock
import android.os.VibrationEffect
import android.os.Vibrator
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.PointerIcon
import android.view.View
import java.nio.ByteBuffer

/**
 * Touches, mice, touchpads, keyboards and gamepads, passed on to Rust.
 *
 * winit reads the native input queue, but makes touches of mice and drops
 * hovering, wheels, buttons and gamepads. So the activity gives up that queue
 * and gets the events here instead.
 */
internal class InputForwarder(private val decor: View) : InputManager.InputDeviceListener {
    private var lastX = 0f
    private var lastY = 0f
    private var mouseBackAt = 0L

    /** The mouse was used last, and its pointer is over the app. */
    private var mouseInside = false

    /** Moves right away instead of once a frame. */
    fun unbuffered() {
        if (Build.VERSION.SDK_INT >= 30) {
            decor.requestUnbufferedDispatch(
                InputDevice.SOURCE_CLASS_POINTER or InputDevice.SOURCE_CLASS_JOYSTICK or
                    InputDevice.SOURCE_CLASS_TRACKBALL,
            )
        }
    }

    /** Back; `button`: not by a swipe. */
    fun back(button: Boolean) {
        when {
            // A mouse's back button also arrives as Back.
            SystemClock.uptimeMillis() - mouseBackAt < 300 -> {}
            // From Android 16 as nothing else.
            button && mouseInside -> {
                OrielActivity.nativeMouseButton(MotionEvent.BUTTON_BACK, true)
                OrielActivity.nativeMouseButton(MotionEvent.BUTTON_BACK, false)
            }
            else -> OrielActivity.nativeBack()
        }
    }

    fun motion(e: MotionEvent): Boolean {
        if (e.isFromSource(InputDevice.SOURCE_JOYSTICK)) {
            if (e.actionMasked == MotionEvent.ACTION_MOVE) axes(e)
            return true
        }
        if (e.isFromSource(InputDevice.SOURCE_MOUSE)) {
            when (if (Build.VERSION.SDK_INT >= 29) e.classification else 0) {
                TWO_FINGER_SWIPE -> scrollGesture(e)
                MULTI_FINGER_SWIPE -> {}
                PINCH -> touch(e)
                else -> mouse(e)
            }
            return true
        }
        if (!e.isFromSource(InputDevice.SOURCE_CLASS_POINTER)) return false
        touch(e)
        return true
    }

    private fun touch(e: MotionEvent) {
        mouseInside = false
        if (e.actionMasked == MotionEvent.ACTION_DOWN) decor.requestUnbufferedDispatch(e)
        val age = (SystemClock.uptimeMillis() - e.eventTime).toInt()
        fun send(phase: Int, i: Int) =
            OrielActivity.nativeTouch(phase, e.getPointerId(i), e.getX(i), e.getY(i), age)
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> send(0, e.actionIndex)
            MotionEvent.ACTION_MOVE -> for (i in 0 until e.pointerCount) send(1, i)
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> send(2, e.actionIndex)
            MotionEvent.ACTION_CANCEL -> for (i in 0 until e.pointerCount) send(3, i)
        }
    }

    /** Two fingers on a touchpad: Android moves a made-up finger. */
    private fun scrollGesture(e: MotionEvent) {
        if (e.actionMasked == MotionEvent.ACTION_MOVE) {
            OrielActivity.nativeScroll(e.x - lastX, e.y - lastY)
        }
        lastX = e.x
        lastY = e.y
    }

    private fun mouse(e: MotionEvent) {
        mouseInside = true
        when (e.actionMasked) {
            MotionEvent.ACTION_SCROLL -> wheel(e)
            // Also sent before a button goes down.
            MotionEvent.ACTION_HOVER_EXIT -> {
                val inside = e.x >= 0 && e.y >= 0 && e.x < decor.width && e.y < decor.height
                if (!inside && e.buttonState == 0) {
                    mouseInside = false
                    OrielActivity.nativeMouseLeft()
                }
            }
            else -> {
                var buttons = e.buttonState
                // Events made by software may not name a button.
                val pressed = e.actionMasked == MotionEvent.ACTION_DOWN ||
                    e.actionMasked == MotionEvent.ACTION_MOVE
                if (pressed && buttons == 0) buttons = MotionEvent.BUTTON_PRIMARY
                if (e.actionMasked == MotionEvent.ACTION_CANCEL) buttons = 0
                noteBack(e)
                OrielActivity.nativeMouse(e.x, e.y, buttons)
            }
        }
    }

    private fun wheel(e: MotionEvent) = OrielActivity.nativeWheel(
        e.getAxisValue(MotionEvent.AXIS_HSCROLL),
        e.getAxisValue(MotionEvent.AXIS_VSCROLL),
    )

    private fun noteBack(e: MotionEvent) {
        val released = e.actionMasked == MotionEvent.ACTION_BUTTON_RELEASE
        if (e.buttonState and MotionEvent.BUTTON_BACK != 0 ||
            released && e.actionButton == MotionEvent.BUTTON_BACK
        ) {
            mouseBackAt = SystemClock.uptimeMillis()
        }
    }

    /** While the pointer is captured: mice send motion, touchpads fingers. */
    fun captured(e: MotionEvent): Boolean {
        mouseInside = true
        if (e.actionMasked == MotionEvent.ACTION_SCROLL) {
            wheel(e)
            return true
        }
        noteBack(e)
        var dx = 0f
        var dy = 0f
        if (e.isFromSource(InputDevice.SOURCE_TOUCHPAD)) {
            if (e.actionMasked == MotionEvent.ACTION_MOVE) {
                dx = e.x - lastX
                dy = e.y - lastY
                if (e.pointerCount > 1) {
                    OrielActivity.nativeScroll(dx, dy)
                    dx = 0f
                    dy = 0f
                }
            }
            // The first finger may be the one lifted.
            val first = if (e.actionMasked == MotionEvent.ACTION_POINTER_UP && e.actionIndex == 0) 1 else 0
            lastX = e.getX(first)
            lastY = e.getY(first)
        } else {
            for (h in 0 until e.historySize) {
                dx += e.getHistoricalX(h)
                dy += e.getHistoricalY(h)
            }
            dx += e.x
            dy += e.y
        }
        OrielActivity.nativeMouseMotion(dx, dy, e.buttonState)
        return true
    }

    fun key(e: KeyEvent): Boolean {
        if (e.action != KeyEvent.ACTION_DOWN && e.action != KeyEvent.ACTION_UP) return false
        val down = e.action == KeyEvent.ACTION_DOWN
        val code = e.keyCode
        if (code == KeyEvent.KEYCODE_BACK) {
            // From Android 13 a callback instead (see OrielActivity).
            if (Build.VERSION.SDK_INT >= 33) return false
            if (!down && !e.isCanceled) back(e.isFromSource(InputDevice.SOURCE_MOUSE))
            return true
        }
        if (code == KeyEvent.KEYCODE_FORWARD) {
            if (e.repeatCount == 0) OrielActivity.nativeMouseButton(MotionEvent.BUTTON_FORWARD, down)
            return true
        }
        val dpad = code in KeyEvent.KEYCODE_DPAD_UP..KeyEvent.KEYCODE_DPAD_CENTER
        if (KeyEvent.isGamepadButton(code) || dpad && e.isFromSource(InputDevice.SOURCE_GAMEPAD)) {
            if (e.repeatCount == 0) OrielActivity.nativeGamepadKey(e.deviceId, code, down)
            return true
        }
        // Volume, media, power...; Menu is also a key on PC keyboards.
        if (e.isSystem && code != KeyEvent.KEYCODE_MENU) return false
        val char = e.unicodeChar
        return OrielActivity.nativeHardwareKey(
            e.scanCode, code, down, e.repeatCount > 0, e.metaState, if (char > 0) char else 0,
        )
    }

    private fun axes(e: MotionEvent) {
        fun axis(a: Int) = e.getAxisValue(a)
        // The right stick is Z/RZ, on some controllers RX/RY.
        val z = e.device?.getMotionRange(MotionEvent.AXIS_Z, e.source) != null
        OrielActivity.nativeGamepadAxes(
            e.deviceId,
            floatArrayOf(
                axis(MotionEvent.AXIS_X),
                axis(MotionEvent.AXIS_Y),
                axis(if (z) MotionEvent.AXIS_Z else MotionEvent.AXIS_RX),
                axis(if (z) MotionEvent.AXIS_RZ else MotionEvent.AXIS_RY),
                maxOf(axis(MotionEvent.AXIS_LTRIGGER), axis(MotionEvent.AXIS_BRAKE)),
                maxOf(axis(MotionEvent.AXIS_RTRIGGER), axis(MotionEvent.AXIS_GAS)),
                axis(MotionEvent.AXIS_HAT_X),
                axis(MotionEvent.AXIS_HAT_Y),
            ),
        )
    }

    override fun onInputDeviceAdded(id: Int) {}

    override fun onInputDeviceChanged(id: Int) {}

    override fun onInputDeviceRemoved(id: Int) {
        mouseInside = false
        OrielActivity.nativeGamepadRemoved(id)
    }

    /** Play a host's rumble (0–65535 each) on a controller. */
    fun rumble(device: Int, strong: Int, weak: Int) {
        val d = InputDevice.getDevice(device) ?: return
        fun effect(v: Int) =
            VibrationEffect.createOneShot(RUMBLE_MS, (v * 255 / 65535).coerceIn(1, 255))
        if (Build.VERSION.SDK_INT >= 31) {
            val m = d.vibratorManager
            val ids = m.vibratorIds
            if (ids.isEmpty()) return
            if (strong == 0 && weak == 0) return m.cancel()
            if (ids.size == 1) {
                return m.vibrate(CombinedVibration.createParallel(effect(maxOf(strong, weak))))
            }
            val both = CombinedVibration.startParallel()
            if (strong > 0) both.addVibrator(ids[0], effect(strong))
            if (weak > 0) both.addVibrator(ids[1], effect(weak))
            m.vibrate(both.combine())
        } else {
            @Suppress("DEPRECATION")
            val v: Vibrator = d.vibrator
            if (strong == 0 && weak == 0) v.cancel() else v.vibrate(effect(maxOf(strong, weak)))
        }
    }

    /** The mouse pointer: an image, nothing (`hidden`) or the system's. */
    fun setPointer(hidden: Boolean, rgba: ByteArray?, width: Int, height: Int, hotX: Int, hotY: Int) {
        decor.pointerIcon = when {
            hidden -> PointerIcon.getSystemIcon(decor.context, PointerIcon.TYPE_NULL)
            rgba != null && width > 0 && height > 0 -> {
                val image = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
                image.isPremultiplied = false
                val pixels = IntArray(width * height)
                val b = ByteBuffer.wrap(rgba)
                for (i in pixels.indices) {
                    val r = b.get().toInt() and 0xff
                    val g = b.get().toInt() and 0xff
                    val blue = b.get().toInt() and 0xff
                    val a = b.get().toInt() and 0xff
                    pixels[i] = (a shl 24) or (r shl 16) or (g shl 8) or blue
                }
                image.setPixels(pixels, 0, width, 0, 0, width, height)
                image.isPremultiplied = true
                PointerIcon.create(
                    image,
                    hotX.coerceIn(0, width - 1).toFloat(),
                    hotY.coerceIn(0, height - 1).toFloat(),
                )
            }
            else -> null
        }
    }

    private companion object {
        /** MotionEvent.CLASSIFICATION_*, public from Android 14 and 15. */
        const val TWO_FINGER_SWIPE = 3
        const val MULTI_FINGER_SWIPE = 4
        const val PINCH = 5

        /** Until the host says otherwise, as on the desktop. */
        const val RUMBLE_MS = 60_000L
    }
}
