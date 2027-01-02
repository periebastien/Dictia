package app.dictia

import android.annotation.SuppressLint
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Intent
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.inputmethodservice.InputMethodService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.text.TextUtils
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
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
        getSystemService(ClipboardManager::class.java).addPrimaryClipChangedListener(clipListener)
    }

    override fun onDestroy() {
        dictator.release()
        getSystemService(ClipboardManager::class.java).removePrimaryClipChangedListener(clipListener)
        super.onDestroy()
    }

    /** Jamais en plein écran (paysage) : le champ reste visible. */
    override fun onEvaluateFullscreenMode() = false

    override fun onCreateInputView(): View {
        val density = resources.displayMetrics.density
        val bar = (46 * density).toInt()
        // Grand écran (Galaxy Z Fold déplié, tablette, paysage) : clavier
        // centré et limité en largeur, pour des touches à portée des pouces.
        val content = minOf(resources.displayMetrics.widthPixels, (MAX_WIDTH_DP * density).toInt())

        val toolbar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        toolbar.addView(arrow("◀", KeyEvent.KEYCODE_DPAD_LEFT), LinearLayout.LayoutParams(0, bar, 0.8f))
        val language = toolButton("Langues") { togglePanel(Panel.LANGUAGES) }
        toolbar.addView(language, toolParams(bar))
        toolbar.addView(iconButton("📋", "Presse-papiers") { togglePanel(Panel.CLIPS) }, toolParams(bar, 0.9f))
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
        toolbar.addView(iconButton("😊", "Émoticônes") { togglePanel(Panel.EMOJIS) }, toolParams(bar, 0.9f))
        val style = toolButton("Mise en forme") { togglePanel(Panel.STYLES) }
        toolbar.addView(style, toolParams(bar))
        toolbar.addView(arrow("▶", KeyEvent.KEYCODE_DPAD_RIGHT), LinearLayout.LayoutParams(0, bar, 0.8f))

        val view = KeysView(this).apply {
            topInset = bar
            listener = this@DictiaKeyboard
        }
        val choices = ScrollView(this).apply { visibility = View.GONE }
        mic = bubble
        keys = view
        languageButton = language
        styleButton = style
        panel = choices
        // Vue recréée (écran plié ou déplié, rotation) : aucun panneau ouvert.
        openPanel = null
        refreshToolbar()
        return FrameLayout(this).apply {
            setBackgroundColor(BACKGROUND)
            addView(toolbar, FrameLayout.LayoutParams(content, bar, Gravity.CENTER_HORIZONTAL))
            // Les touches par-dessus : la bulle des accents peut couvrir la barre.
            addView(view, FrameLayout.LayoutParams(content, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.CENTER_HORIZONTAL))
            // Panneau des langues ou de la mise en forme, à la place des touches.
            addView(
                choices,
                FrameLayout.LayoutParams(content, view.keysHeight, Gravity.CENTER_HORIZONTAL).apply { topMargin = bar },
            )
        }
    }

    // --- Barre du haut : langues et mise en forme -----------------------------

    private enum class Panel { LANGUAGES, STYLES, CLIPS, EMOJIS }

    private var panel: ScrollView? = null
    private var openPanel: Panel? = null
    private var languageButton: TextView? = null
    private var styleButton: TextView? = null

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    private fun toolParams(bar: Int, weight: Float = 1.2f) = LinearLayout.LayoutParams(0, bar - dp(10), weight).apply {
        marginStart = dp(2)
        marginEnd = dp(2)
    }

    private fun iconButton(icon: String, description: String, onClick: () -> Unit) =
        toolButton(description, onClick).apply {
            text = icon
            textSize = 17f
        }

    private fun toolButton(description: String, onClick: () -> Unit) = TextView(this).apply {
        contentDescription = description
        textSize = 13f
        gravity = Gravity.CENTER
        maxLines = 1
        setTypeface(typeface, Typeface.BOLD)
        background = rounded(KEY_SPECIAL)
        setOnClickListener {
            it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
            onClick()
        }
    }

    private fun rounded(color: Int) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = dp(8).toFloat()
    }

    /** Libellés de la barre : « FR », « FR→EN », « Brut », « Pro »… */
    private fun refreshToolbar() {
        val prefs = Prefs.load(this)
        val spoken = prefs.apiLanguage.uppercase().ifEmpty { "Auto" }
        val target = Formatting.translateTo(prefs.writeLanguage, prefs.apiLanguage)
        languageButton?.apply {
            text = if (target == null) spoken else "$spoken→${target.uppercase()}"
            setTextColor(if (target == null) TEXT else AMBER)
        }
        val style = Formatting.style(prefs.style)
        styleButton?.apply {
            text = style?.short ?: "Brut"
            setTextColor(if (style == null) TEXT else AMBER)
        }
    }

    private fun togglePanel(which: Panel) {
        if (openPanel == which) closePanel() else showPanel(which)
    }

    private fun showPanel(which: Panel) {
        val panel = panel ?: return
        openPanel = which
        panel.removeAllViews()
        panel.addView(
            when (which) {
                Panel.LANGUAGES -> languagesContent()
                Panel.STYLES -> stylesContent()
                Panel.CLIPS -> clipsContent()
                Panel.EMOJIS -> emojisContent()
            },
        )
        panel.scrollTo(0, 0)
        panel.visibility = View.VISIBLE
        keys?.visibility = View.INVISIBLE
    }

    private fun closePanel() {
        openPanel = null
        panel?.visibility = View.GONE
        keys?.visibility = View.VISIBLE
    }

    private fun save(change: (Prefs) -> Prefs) {
        change(Prefs.load(this)).save(this)
        refreshToolbar()
    }

    private fun languagesContent(): View {
        val prefs = Prefs.load(this)
        val enabled = Formatting.parseLanguages(prefs.languages)
        val spoken = prefs.apiLanguage
        val target = Formatting.translateTo(prefs.writeLanguage, spoken).orEmpty()
        return column().apply {
            title("Je parle")
            grid(listOf("auto" to "Auto") + enabled.map { it to Formatting.languageName(it) }, spoken.ifEmpty { "auto" }) { code ->
                save { it.copy(language = code) }
                closePanel()
            }
            title("J'écris en")
            grid(listOf("" to "Comme je parle") + enabled.map { it to Formatting.languageName(it) }, target) { code ->
                save { it.copy(writeLanguage = code) }
                closePanel()
            }
            title("Langues proposées")
            grid(Formatting.LANGUAGES, null, selected = { it in enabled }) { code ->
                val now = if (code in enabled) enabled - code else enabled + code
                save {
                    it.copy(
                        languages = now.joinToString(","),
                        writeLanguage = if (it.writeLanguage == code && code !in now) "" else it.writeLanguage,
                        language = if (it.language == code && code !in now) "auto" else it.language,
                    )
                }
                showPanel(Panel.LANGUAGES)
            }
        }
    }

    private fun stylesContent(): View {
        val prefs = Prefs.load(this)
        val current = Formatting.style(prefs.style)?.id.orEmpty()
        return column().apply {
            title("Mise en forme par l'IA")
            grid(listOf("" to "Brut") + Formatting.STYLES.map { it.id to it.name }, current, columns = 2) { id ->
                save { it.copy(style = id) }
                closePanel()
            }
        }
    }

    // --- Presse-papiers -------------------------------------------------------

    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener { rememberClip() }

    /** Garde le texte copié (sauf s'il est marqué sensible, ex. mot de passe). */
    private fun rememberClip() {
        val clip = runCatching { getSystemService(ClipboardManager::class.java).primaryClip }.getOrNull() ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            clip.description.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE) == true
        ) {
            return
        }
        val text = clip.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString() ?: return
        if (text.isNotBlank()) Clips.addClip(this, text)
    }

    private fun clipsContent(): View {
        val clips = Clips.clips(this)
        return column().apply {
            val header = LinearLayout(context).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
            header.addView(
                label("Presse-papiers : touchez pour coller"),
                LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f),
            )
            if (clips.isNotEmpty()) {
                header.addView(
                    chip("Tout effacer", false) {
                        Clips.clearClips(this@DictiaKeyboard)
                        showPanel(Panel.CLIPS)
                    },
                    LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, dp(34)).apply { setMargins(dp(3), dp(3), dp(3), dp(3)) },
                )
            }
            addView(header)
            if (clips.isEmpty()) {
                addView(label("Copiez du texte : il apparaîtra ici."))
            }
            for (text in clips) {
                val row = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL }
                row.addView(
                    chip(text.trim(), false) {
                        lockLive()
                        currentInputConnection?.commitText(text, 1)
                        closePanel()
                    }.apply {
                        maxLines = 2
                        ellipsize = TextUtils.TruncateAt.END
                        gravity = Gravity.CENTER_VERTICAL
                        setPadding(dp(10), dp(6), dp(10), dp(6))
                    },
                    LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply { setMargins(dp(3), dp(3), dp(3), dp(3)) },
                )
                row.addView(
                    chip("✕", false) {
                        Clips.removeClip(this@DictiaKeyboard, text)
                        showPanel(Panel.CLIPS)
                    }.apply { contentDescription = "Retirer" },
                    LinearLayout.LayoutParams(dp(44), dp(44)).apply { setMargins(dp(3), dp(3), dp(3), dp(3)) },
                )
                addView(row)
            }
        }
    }

    // --- Émoticônes ----------------------------------------------------------

    private fun emojisContent(): View = column().apply {
        val header = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL }
        header.addView(
            chip("ABC", false) { closePanel() },
            LinearLayout.LayoutParams(0, dp(40), 1f).apply { setMargins(dp(3), dp(3), dp(3), dp(3)) },
        )
        header.addView(
            chip("⌫", false) { onDelete() },
            LinearLayout.LayoutParams(0, dp(40), 1f).apply { setMargins(dp(3), dp(3), dp(3), dp(3)) },
        )
        addView(header)
        val recent = Clips.recentEmojis(this@DictiaKeyboard)
        if (recent.isNotEmpty()) {
            title("Récents")
            emojiGrid(recent)
        }
        for ((name, emojis) in Clips.EMOJIS) {
            title(name)
            emojiGrid(emojis)
        }
    }

    private fun LinearLayout.emojiGrid(emojis: List<String>) {
        val columns = 8
        for (chunk in emojis.chunked(columns)) {
            val row = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL }
            for (emoji in chunk) {
                row.addView(
                    TextView(context).apply {
                        text = emoji
                        textSize = 24f
                        gravity = Gravity.CENTER
                        setOnClickListener {
                            it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                            lockLive()
                            currentInputConnection?.commitText(emoji, 1)
                            Clips.addEmoji(this@DictiaKeyboard, emoji)
                        }
                    },
                    LinearLayout.LayoutParams(0, dp(46), 1f),
                )
            }
            repeat(columns - chunk.size) { row.addView(View(context), LinearLayout.LayoutParams(0, dp(46), 1f)) }
            addView(row)
        }
    }

    private fun label(text: String) = TextView(this).apply {
        this.text = text
        textSize = 13f
        setTextColor(MUTED)
        setPadding(dp(4), dp(8), dp(4), dp(6))
    }

    private fun chip(text: String, on: Boolean, onClick: () -> Unit) = TextView(this).apply {
        this.text = text
        textSize = 14f
        gravity = Gravity.CENTER
        setTextColor(if (on) INK else TEXT)
        background = rounded(if (on) AMBER else KEY)
        setPadding(dp(10), 0, dp(10), 0)
        setOnClickListener {
            it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
            onClick()
        }
    }

    private fun column() = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(6), dp(2), dp(6), dp(8))
    }

    private fun LinearLayout.title(text: String) {
        addView(
            TextView(context).apply {
                this.text = text
                textSize = 12f
                setTextColor(MUTED)
                setPadding(dp(4), dp(8), dp(4), dp(2))
            },
        )
    }

    /** Boutons en grille ; `current` (ou `selected`) indique ceux en surbrillance. */
    private fun LinearLayout.grid(
        items: List<Pair<String, String>>,
        current: String?,
        columns: Int = 3,
        selected: (String) -> Boolean = { it == current },
        onPick: (String) -> Unit,
    ) {
        for (chunk in items.chunked(columns)) {
            val row = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL }
            for ((id, label) in chunk) {
                val on = selected(id)
                row.addView(
                    TextView(context).apply {
                        text = label
                        textSize = 14f
                        gravity = Gravity.CENTER
                        maxLines = 1
                        setTextColor(if (on) INK else TEXT)
                        background = rounded(if (on) AMBER else KEY)
                        setOnClickListener {
                            it.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                            onPick(id)
                        }
                    },
                    LinearLayout.LayoutParams(0, dp(40), 1f).apply { setMargins(dp(3), dp(3), dp(3), dp(3)) },
                )
            }
            // Cases vides pour garder la même largeur de bouton sur la dernière rangée.
            repeat(columns - chunk.size) { row.addView(View(context), LinearLayout.LayoutParams(0, dp(40), 1f)) }
            addView(row)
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
                moveCursor(code)
                main.postDelayed(this, 60)
            }
        }
        setOnTouchListener { v, e ->
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    v.alpha = 0.5f
                    moveCursor(code)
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

    private fun moveCursor(code: Int) {
        lockLive()
        sendDownUpKeyEvents(code)
    }

    override fun onStartInputView(info: EditorInfo, restarting: Boolean) {
        super.onStartInputView(info, restarting)
        lockLive()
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
        closePanel()
        refreshToolbar()
        updateShift()
        // Texte copié pendant que le clavier n'écoutait pas.
        rememberClip()
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        lockLive()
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
        // Plus de texte provisoire dans le champ : message envoyé, par exemple.
        if (candidatesStart < 0) lockLive()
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
        lockLive()
        ic.commitText(text, 1)
        shift.typed()
        keys?.shift = shift.state
    }

    override fun onDelete() {
        lockLive()
        sendDownUpKeyEvents(KeyEvent.KEYCODE_DEL)
    }

    override fun onSpaceLongPress() {
        getSystemService(InputMethodManager::class.java).showInputMethodPicker()
    }

    override fun onKey(key: KeyLayout.Key) {
        val ic = currentInputConnection ?: return
        when (key.kind) {
            KeyLayout.Kind.SPACE -> {
                lockLive()
                ic.commitText(" ", 1)
            }
            KeyLayout.Kind.ENTER -> {
                lockLive()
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
        // Dictée terminée, annulée ou en erreur : ce qui est affiché reste.
        if (state != Dictator.State.PROCESSING) {
            lockLive()
            live.reset()
        }
    }

    private val live = LiveText()

    /** Temps réel : le texte provisoire (souligné) suit la voix. */
    override fun onPartial(text: String) {
        val ic = currentInputConnection ?: return
        if (currentInputEditorInfo?.inputType == InputType.TYPE_NULL) return
        val wasActive = live.active
        val piece = live.show(text) { around(ic) }
        if (wasActive || piece.isNotEmpty()) ic.setComposingText(piece, 1)
    }

    /** Texte dicté, avec une espace s'il serait collé au mot voisin. */
    override fun onText(text: String) {
        val ic = currentInputConnection ?: return
        val wasActive = live.active
        val piece = live.show(text) { around(ic) }
        // Remplace le texte provisoire, s'il y en a un.
        if (wasActive || piece.isNotEmpty()) ic.commitText(piece, 1)
        live.lock()
    }

    private fun around(ic: InputConnection) =
        ic.getTextBeforeCursor(1, 0)?.lastOrNull() to ic.getTextAfterCursor(1, 0)?.firstOrNull()

    /** Fige le texte provisoire avant une autre modification du champ. */
    private fun lockLive() {
        if (!live.active) return
        currentInputConnection?.finishComposingText()
        live.lock()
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
        const val MUTED = 0xFF9CA3AF.toInt()
        const val MAX_WIDTH_DP = 600
        const val KEY = 0xFF3A3A40.toInt()
        const val KEY_SPECIAL = 0xFF2A2A30.toInt()
        const val AMBER = 0xFFF59E0B.toInt()
        const val INK = 0xFF0E0E12.toInt()
    }
}
