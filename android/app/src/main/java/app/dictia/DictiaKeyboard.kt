package app.dictia

import android.annotation.SuppressLint
import android.content.Intent
import android.inputmethodservice.InputMethodService
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast

/**
 * Clavier Dictia : AZERTY simple, sans correction ni emoji. La barre du
 * haut garde ◀ ▶ (déplacer le curseur) et le micro Dictia au centre.
 *
 * Un clavier n'est jamais désactivé par Android : pas de réactivation à
 * faire, contrairement à la bulle (service d'accessibilité).
 */
class DictiaKeyboard : InputMethodService(), Dictator.Listener, KeysView.Listener {
    private val main = Handler(Looper.getMainLooper())
    private lateinit var dictator: Dictator
    private var keys: KeysView? = null
    private var mic: BubbleView? = null
    private val shift = KeyLayout.Shift()

    override fun onCreate() {
        super.onCreate()
        dictator = Dictator(this, useMicService = false, listener = this)
    }

    override fun onDestroy() {
        dictator.release()
        super.onDestroy()
    }

    /** Jamais en plein écran (paysage) : le champ reste visible. */
    override fun onEvaluateFullscreenMode() = false

    override fun onCreateInputView(): View {
        val density = resources.displayMetrics.density
        val bar = (46 * density).toInt()

        val toolbar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        toolbar.addView(arrow("◀", KeyEvent.KEYCODE_DPAD_LEFT), LinearLayout.LayoutParams(0, bar, 1f))
        val micSize = (36 * density).toInt()
        val bubble = BubbleView(this).apply {
            contentDescription = "Dicter"
            level = { Dictation.level }
            mode = modeOf(dictator.state)
            setOnClickListener {
                it.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
                dictator.toggle()
            }
        }
        toolbar.addView(
            FrameLayout(this).apply {
                addView(bubble, FrameLayout.LayoutParams(micSize, micSize, Gravity.CENTER))
                // Zone de toucher plus large que le dessin du micro.
                setOnClickListener { bubble.performClick() }
            },
            LinearLayout.LayoutParams(0, bar, 1f),
        )
        toolbar.addView(arrow("▶", KeyEvent.KEYCODE_DPAD_RIGHT), LinearLayout.LayoutParams(0, bar, 1f))

        val view = KeysView(this).apply {
            topInset = bar
            listener = this@DictiaKeyboard
        }
        mic = bubble
        keys = view
        return FrameLayout(this).apply {
            setBackgroundColor(BACKGROUND)
            addView(toolbar, FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, bar))
            // Les touches par-dessus : la bulle des accents peut couvrir la barre.
            addView(view, FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT))
        }
    }

    /** Flèche qui déplace le curseur, répétée tant qu'on appuie. */
    @SuppressLint("ClickableViewAccessibility")
    private fun arrow(label: String, code: Int): View = TextView(this).apply {
        text = label
        textSize = 20f
        setTextColor(TEXT)
        gravity = Gravity.CENTER
        contentDescription = if (code == KeyEvent.KEYCODE_DPAD_LEFT) "Curseur à gauche" else "Curseur à droite"
        val repeat = object : Runnable {
            override fun run() {
                sendDownUpKeyEvents(code)
                main.postDelayed(this, 60)
            }
        }
        setOnTouchListener { v, e ->
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    v.alpha = 0.5f
                    sendDownUpKeyEvents(code)
                    main.postDelayed(repeat, 400)
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    v.alpha = 1f
                    main.removeCallbacks(repeat)
                }
            }
            true
        }
    }

    override fun onStartInputView(info: EditorInfo, restarting: Boolean) {
        super.onStartInputView(info, restarting)
        val keys = keys ?: return
        val type = info.inputType and InputType.TYPE_MASK_CLASS
        keys.page = if (type == InputType.TYPE_CLASS_NUMBER || type == InputType.TYPE_CLASS_PHONE) {
            KeyLayout.Page.SYMBOLS
        } else {
            KeyLayout.Page.LETTERS
        }
        keys.enterLabel = when (enterAction(info)) {
            EditorInfo.IME_ACTION_SEARCH -> "🔍"
            EditorInfo.IME_ACTION_DONE -> "✓"
            EditorInfo.IME_ACTION_GO, EditorInfo.IME_ACTION_NEXT, EditorInfo.IME_ACTION_SEND -> "➜"
            else -> "↵"
        }
        if (!restarting) shift.auto(false)
        updateShift()
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        // Clavier fermé pendant l'écoute : le micro s'arrête.
        if (dictator.state == Dictator.State.RECORDING) dictator.cancel()
        super.onFinishInputView(finishingInput)
    }

    override fun onUpdateSelection(
        oldSelStart: Int,
        oldSelEnd: Int,
        newSelStart: Int,
        newSelEnd: Int,
        candidatesStart: Int,
        candidatesEnd: Int,
    ) {
        super.onUpdateSelection(oldSelStart, oldSelEnd, newSelStart, newSelEnd, candidatesStart, candidatesEnd)
        updateShift()
    }

    /** Majuscule automatique en début de phrase, si le champ la demande. */
    private fun updateShift() {
        val ic = currentInputConnection
        val info = currentInputEditorInfo
        if (ic != null && info != null && info.inputType != InputType.TYPE_NULL) {
            shift.auto(ic.getCursorCapsMode(info.inputType) != 0)
        }
        keys?.shift = shift.state
    }

    /** Action de la touche Entrée (Rechercher, Envoyer…), ou null pour un retour à la ligne. */
    private fun enterAction(info: EditorInfo?): Int? {
        info ?: return null
        if ((info.imeOptions and EditorInfo.IME_FLAG_NO_ENTER_ACTION) != 0) return null
        val action = info.imeOptions and EditorInfo.IME_MASK_ACTION
        return action.takeUnless { it == EditorInfo.IME_ACTION_NONE || it == EditorInfo.IME_ACTION_UNSPECIFIED }
    }

    // --- Touches -------------------------------------------------------------

    override fun onChar(text: String) {
        val ic = currentInputConnection ?: return
        ic.commitText(text, 1)
        shift.typed()
        keys?.shift = shift.state
    }

    override fun onDelete() {
        sendDownUpKeyEvents(KeyEvent.KEYCODE_DEL)
    }

    override fun onSpaceLongPress() {
        getSystemService(InputMethodManager::class.java).showInputMethodPicker()
    }

    override fun onKey(key: KeyLayout.Key) {
        val ic = currentInputConnection ?: return
        when (key.kind) {
            KeyLayout.Kind.SPACE -> ic.commitText(" ", 1)
            KeyLayout.Kind.ENTER -> {
                val action = enterAction(currentInputEditorInfo)
                if (action != null) ic.performEditorAction(action) else sendKeyChar('\n')
            }
            KeyLayout.Kind.SHIFT -> {
                shift.tap(SystemClock.uptimeMillis())
                keys?.shift = shift.state
            }
            KeyLayout.Kind.PAGE -> key.page?.let { keys?.page = it }
            else -> Unit
        }
    }

    // --- Dictée --------------------------------------------------------------

    override fun onState(state: Dictator.State) {
        mic?.mode = modeOf(state)
    }

    /** Texte dicté, avec une espace s'il serait collé au mot voisin. */
    override fun onText(text: String) {
        val ic = currentInputConnection ?: return
        val before = ic.getTextBeforeCursor(1, 0)?.lastOrNull()
        val after = ic.getTextAfterCursor(1, 0)?.firstOrNull()
        ic.commitText(TextTools.spaced(before, after, text), 1)
    }

    override fun onMessage(message: String, settings: Boolean) {
        Toast.makeText(this, message, Toast.LENGTH_LONG).show()
        if (settings) {
            startActivity(Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        }
    }

    private fun modeOf(state: Dictator.State) = when (state) {
        Dictator.State.IDLE -> BubbleView.Mode.IDLE
        Dictator.State.RECORDING -> BubbleView.Mode.LISTENING
        Dictator.State.PROCESSING -> BubbleView.Mode.THINKING
    }

    private companion object {
        const val BACKGROUND = 0xFF1C1C21.toInt()
        const val TEXT = 0xFFF2F2F2.toInt()
    }
}
