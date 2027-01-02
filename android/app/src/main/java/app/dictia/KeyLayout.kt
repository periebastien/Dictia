package app.dictia

/**
 * Disposition du clavier Dictia (AZERTY français), sans dépendance Android
 * (testée sous JVM). Chaque rangée fait 10 unités de large.
 */
object KeyLayout {
    enum class Page { LETTERS, SYMBOLS, MORE }

    enum class Kind { CHAR, SHIFT, DELETE, ENTER, SPACE, PAGE }

    data class Key(
        val kind: Kind,
        val label: String = "",
        val width: Float = 1f,
        /** Page ouverte par une touche [Kind.PAGE]. */
        val page: Page? = null,
    )

    /** Variantes proposées par un appui long (accents surtout). */
    private val VARIANTS = mapOf(
        "a" to listOf("à", "â", "æ", "ä"),
        "e" to listOf("é", "è", "ê", "ë"),
        "i" to listOf("î", "ï"),
        "o" to listOf("ô", "œ", "ö"),
        "u" to listOf("ù", "û", "ü"),
        "y" to listOf("ÿ"),
        "c" to listOf("ç"),
        "n" to listOf("ñ"),
        "'" to listOf("’", "\""),
        "." to listOf("…", "!", "?"),
        "," to listOf(";", ":"),
        "-" to listOf("–", "—"),
        "€" to listOf("$", "£"),
    )

    fun variants(text: String): List<String> {
        val lower = text.lowercase()
        val found = VARIANTS[lower] ?: return emptyList()
        return if (lower != text) found.map { it.uppercase() } else found
    }

    fun rows(page: Page): List<List<Key>> = when (page) {
        Page.LETTERS -> listOf(
            chars("azertyuiop"),
            chars("qsdfghjklm"),
            listOf(Key(Kind.SHIFT, "⇧", 1.5f)) + chars("wxcvbn'") + Key(Kind.DELETE, "⌫", 1.5f),
            bottom(Key(Kind.PAGE, "?123", 1.5f, Page.SYMBOLS)),
        )
        Page.SYMBOLS -> listOf(
            chars("1234567890"),
            chars("@#€_&-+()/"),
            listOf(Key(Kind.PAGE, "=\\<", 1.5f, Page.MORE)) + chars("*\"':;!?") + Key(Kind.DELETE, "⌫", 1.5f),
            bottom(Key(Kind.PAGE, "ABC", 1.5f, Page.LETTERS)),
        )
        Page.MORE -> listOf(
            chars("~`|•%°^÷×="),
            chars("{}[]<>\\$£§"),
            listOf(Key(Kind.PAGE, "?123", 1.5f, Page.SYMBOLS)) + chars("«»©®™¿¡") + Key(Kind.DELETE, "⌫", 1.5f),
            bottom(Key(Kind.PAGE, "ABC", 1.5f, Page.LETTERS)),
        )
    }

    private fun chars(text: String) = text.map { Key(Kind.CHAR, it.toString()) }

    private fun bottom(page: Key) = listOf(
        page,
        Key(Kind.CHAR, ","),
        Key(Kind.SPACE, "", 5f),
        Key(Kind.CHAR, "."),
        Key(Kind.ENTER, "↵", 1.5f),
    )

    /**
     * Majuscule : un appui = la lettre suivante, deux appuis rapprochés =
     * verrouillage, un nouvel appui = retour aux minuscules.
     */
    class Shift {
        enum class State { OFF, ONCE, LOCKED }

        var state = State.OFF
            private set
        private var lastTap = Long.MIN_VALUE / 2

        fun tap(now: Long) {
            state = when (state) {
                State.OFF -> State.ONCE
                State.ONCE -> if (now - lastTap < DOUBLE_TAP_MS) State.LOCKED else State.OFF
                State.LOCKED -> State.OFF
            }
            lastTap = now
        }

        /** Après une lettre tapée : la majuscule unique retombe. */
        fun typed() {
            if (state == State.ONCE) state = State.OFF
        }

        /** Majuscule automatique (début de phrase), sans toucher au verrouillage. */
        fun auto(capitalize: Boolean) {
            if (state != State.LOCKED) state = if (capitalize) State.ONCE else State.OFF
        }

        fun apply(text: String) = if (state == State.OFF) text else text.uppercase()

        private companion object {
            const val DOUBLE_TAP_MS = 350
        }
    }
}
