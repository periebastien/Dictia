package app.dictia

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.os.Handler
import android.os.Looper
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import app.dictia.KeyLayout.Kind

/**
 * Touches du clavier, dessinées dans une seule vue (rapide à afficher).
 *
 * La vue couvre aussi la barre du haut (`topInset`) : les appuis dans cette
 * zone passent à la barre placée dessous, mais la bulle des accents des
 * touches de la première rangée peut s'y afficher.
 */
class KeysView(context: Context) : View(context) {
    interface Listener {
        fun onKey(key: KeyLayout.Key)

        /** Texte d'une touche caractère (ou d'une variante choisie). */
        fun onChar(text: String)
        fun onDelete()
        fun onSpaceLongPress()
    }

    var listener: Listener? = null

    /** Hauteur de la barre du haut, au-dessus des touches. */
    var topInset = 0

    var page = KeyLayout.Page.LETTERS
        set(value) {
            field = value
            layoutKeys()
            invalidate()
        }

    var shift = KeyLayout.Shift.State.OFF
        set(value) {
            if (field == value) return
            field = value
            invalidate()
        }

    var enterLabel = "↵"
        set(value) {
            field = value
            invalidate()
        }

    private class Placed(val key: KeyLayout.Key, val rect: RectF)

    private val density = resources.displayMetrics.density
    /** 54 dp, moins sur un écran bas (téléphone en paysage) pour laisser voir le champ. */
    private val rowHeight = minOf(54 * density, resources.displayMetrics.heightPixels * 0.105f).toInt()

    /** Hauteur des quatre rangées de touches (sans la barre du haut). */
    val keysHeight get() = rowHeight * 4
    private val gap = 3 * density
    private val radius = 7 * density
    private var placed = emptyList<Placed>()
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { textAlign = Paint.Align.CENTER }
    private val timer = Handler(Looper.getMainLooper())

    // Appui en cours.
    private var pointer = -1
    private var pressed: Placed? = null
    private var longPressed = false
    private var variants = emptyList<String>()
    private var variantIndex = 0
    private val popup = RectF()

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val width = MeasureSpec.getSize(widthMeasureSpec)
        setMeasuredDimension(width, topInset + keysHeight)
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) = layoutKeys()

    private fun layoutKeys() {
        val unit = width / 10f
        val out = mutableListOf<Placed>()
        for ((r, row) in KeyLayout.rows(page).withIndex()) {
            var x = 0f
            val top = (topInset + r * rowHeight).toFloat()
            for (key in row) {
                val w = key.width * unit
                out += Placed(key, RectF(x, top, x + w, top + rowHeight))
                x += w
            }
        }
        placed = out
    }

    // --- Dessin --------------------------------------------------------------

    override fun onDraw(canvas: Canvas) {
        for (p in placed) drawKey(canvas, p)
        if (variants.isNotEmpty()) drawPopup(canvas)
    }

    private fun drawKey(canvas: Canvas, p: Placed) {
        val key = p.key
        val r = RectF(p.rect.left + gap, p.rect.top + gap, p.rect.right - gap, p.rect.bottom - gap)
        val down = pressed === p
        paint.color = when {
            key.kind == Kind.ENTER -> if (down) AMBER_DOWN else AMBER
            key.kind == Kind.SHIFT && shift != KeyLayout.Shift.State.OFF -> AMBER
            down -> KEY_DOWN
            key.kind == Kind.CHAR || key.kind == Kind.SPACE -> KEY
            else -> KEY_SPECIAL
        }
        canvas.drawRoundRect(r, radius, radius, paint)

        val dark = key.kind == Kind.ENTER || (key.kind == Kind.SHIFT && shift != KeyLayout.Shift.State.OFF)
        paint.color = if (dark) INK else TEXT
        val label = when (key.kind) {
            Kind.CHAR -> if (page == KeyLayout.Page.LETTERS) applyShift(key.label) else key.label
            Kind.SHIFT -> if (shift == KeyLayout.Shift.State.LOCKED) "⇪" else "⇧"
            Kind.ENTER -> enterLabel
            Kind.SPACE -> "Dictia"
            else -> key.label
        }
        paint.textSize = when (key.kind) {
            Kind.CHAR -> 23 * density
            Kind.SPACE -> 13 * density
            Kind.PAGE -> 15 * density
            else -> 21 * density
        }
        if (key.kind == Kind.SPACE) paint.color = MUTED
        val y = r.centerY() - (paint.descent() + paint.ascent()) / 2
        canvas.drawText(label, r.centerX(), y, paint)
    }

    private fun drawPopup(canvas: Canvas) {
        paint.color = POPUP
        canvas.drawRoundRect(popup, radius, radius, paint)
        val cell = popup.width() / variants.size
        for ((i, v) in variants.withIndex()) {
            val r = RectF(popup.left + i * cell, popup.top, popup.left + (i + 1) * cell, popup.bottom)
            if (i == variantIndex) {
                paint.color = AMBER
                canvas.drawRoundRect(r, radius, radius, paint)
            }
            paint.color = if (i == variantIndex) INK else TEXT
            paint.textSize = 23 * density
            canvas.drawText(v, r.centerX(), r.centerY() - (paint.descent() + paint.ascent()) / 2, paint)
        }
    }

    private fun applyShift(text: String) = if (shift == KeyLayout.Shift.State.OFF) text else text.uppercase()

    // --- Appuis --------------------------------------------------------------

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(e: MotionEvent): Boolean {
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                if (e.y < topInset) return false
                press(e.getPointerId(0), e.x, e.y)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                // Frappe rapide : la touche précédente est validée tout de suite.
                release()
                val i = e.actionIndex
                if (e.getY(i) >= topInset) press(e.getPointerId(i), e.getX(i), e.getY(i))
            }
            MotionEvent.ACTION_MOVE -> {
                val i = e.findPointerIndex(pointer)
                if (i >= 0 && variants.isNotEmpty()) {
                    val cell = popup.width() / variants.size
                    val index = ((e.getX(i) - popup.left) / cell).toInt().coerceIn(0, variants.size - 1)
                    if (index != variantIndex) {
                        variantIndex = index
                        invalidate()
                    }
                }
            }
            MotionEvent.ACTION_POINTER_UP -> if (e.getPointerId(e.actionIndex) == pointer) release()
            MotionEvent.ACTION_UP -> release()
            MotionEvent.ACTION_CANCEL -> reset()
        }
        return true
    }

    private fun press(id: Int, x: Float, y: Float) {
        val hit = placed.firstOrNull { it.rect.contains(x, y) } ?: return
        pointer = id
        pressed = hit
        longPressed = false
        performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
        when (hit.key.kind) {
            Kind.DELETE -> {
                listener?.onDelete()
                timer.postDelayed(repeatDelete, REPEAT_START_MS)
            }
            Kind.CHAR, Kind.SPACE -> timer.postDelayed(longPress, LONG_PRESS_MS)
            else -> Unit
        }
        invalidate()
    }

    private val repeatDelete = object : Runnable {
        override fun run() {
            listener?.onDelete()
            timer.postDelayed(this, REPEAT_MS)
        }
    }

    private val longPress = Runnable {
        val p = pressed ?: return@Runnable
        longPressed = true
        if (p.key.kind == Kind.SPACE) {
            listener?.onSpaceLongPress()
            return@Runnable
        }
        val text = if (page == KeyLayout.Page.LETTERS) applyShift(p.key.label) else p.key.label
        val found = KeyLayout.variants(text)
        if (found.isEmpty()) {
            longPressed = false
            return@Runnable
        }
        variants = found
        variantIndex = 0
        // Bulle au-dessus de la touche, dans les limites de la vue.
        val cell = p.rect.width()
        val total = cell * found.size
        val left = (p.rect.left).coerceIn(0f, (width - total).coerceAtLeast(0f))
        popup.set(left, p.rect.top - rowHeight, left + total, p.rect.top)
        performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
        invalidate()
    }

    /** Fin de l'appui : la touche (ou la variante choisie) est envoyée. */
    private fun release() {
        val p = pressed ?: return
        timer.removeCallbacks(longPress)
        timer.removeCallbacks(repeatDelete)
        when {
            variants.isNotEmpty() -> listener?.onChar(variants[variantIndex])
            longPressed -> Unit
            p.key.kind == Kind.CHAR -> listener?.onChar(
                if (page == KeyLayout.Page.LETTERS) applyShift(p.key.label) else p.key.label,
            )
            p.key.kind == Kind.DELETE -> Unit
            else -> listener?.onKey(p.key)
        }
        reset()
    }

    private fun reset() {
        timer.removeCallbacks(longPress)
        timer.removeCallbacks(repeatDelete)
        pointer = -1
        pressed = null
        longPressed = false
        variants = emptyList()
        invalidate()
    }

    private companion object {
        const val LONG_PRESS_MS = 300L
        const val REPEAT_START_MS = 400L
        const val REPEAT_MS = 50L
        const val KEY = 0xFF3A3A40.toInt()
        const val KEY_SPECIAL = 0xFF2A2A30.toInt()
        const val KEY_DOWN = 0xFF55555D.toInt()
        const val POPUP = 0xFF4A4A52.toInt()
        const val AMBER = 0xFFF59E0B.toInt()
        const val AMBER_DOWN = 0xFFD97706.toInt()
        const val INK = 0xFF0E0E12.toInt()
        const val TEXT = 0xFFF2F2F2.toInt()
        const val MUTED = 0xFF9CA3AF.toInt()
    }
}
