package app.dictia

/**
 * Texte d'une dictée affiché en direct dans le champ, sans dépendance Android
 * (testé sous JVM). Il reste provisoire (remplacé à chaque étape) jusqu'à la
 * fin, ou jusqu'à ce que l'utilisateur tape une touche ou envoie son message :
 * ce qui est déjà affiché est alors figé et seule la suite est ajoutée.
 */
class LiveText {
    /** Début de la dictée déjà figé dans le champ. */
    private var locked = ""

    /** Dernière version affichée de la dictée entière. */
    private var shown = ""

    /** Vrai tant que le champ contient du texte provisoire. */
    var active = false
        private set

    private var before: Char? = null
    private var after: Char? = null

    /**
     * Texte provisoire à afficher pour la dictée entière `full`. `around` donne
     * les caractères voisins du curseur ; lu seulement si rien n'est provisoire.
     */
    fun show(full: String, around: () -> Pair<Char?, Char?>): String {
        if (!active) {
            val (b, a) = around()
            before = b
            after = a
        }
        val piece = if (locked.isEmpty()) {
            TextTools.spaced(before, after, full)
        } else {
            val rest = rest(locked, full)
            if (before?.isWhitespace() != false) rest.trimStart() else rest
        }
        shown = full
        active = active || piece.isNotEmpty()
        return piece
    }

    /** Fige ce qui est affiché. */
    fun lock() {
        if (!active) return
        locked = shown
        active = false
    }

    /** Nouvelle dictée. */
    fun reset() {
        locked = ""
        shown = ""
        active = false
    }

    companion object {
        /**
         * Suite de `full` après `locked`. Si le début a changé entre-temps
         * (ponctuation, remplacement), on saute le même nombre de mots.
         */
        fun rest(locked: String, full: String): String {
            if (full.startsWith(locked)) return full.substring(locked.length)
            val done = words(locked).size
            val left = words(full).drop(done)
            return if (left.isEmpty()) "" else " " + left.joinToString(" ")
        }

        private fun words(text: String) = text.split(Regex("\\s+")).filter { it.isNotEmpty() }
    }
}
