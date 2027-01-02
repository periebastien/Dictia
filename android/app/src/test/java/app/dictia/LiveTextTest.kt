package app.dictia

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class LiveTextTest {
    private val empty: () -> Pair<Char?, Char?> = { null to null }

    @Test
    fun growsThenIsReplacedByTheFinalText() {
        val live = LiveText()
        // Le champ contient déjà « Salut » : l'espace est gardée à chaque étape.
        assertEquals(" Bon", live.show("Bon") { 't' to null })
        assertEquals(" Bonjour à", live.show("Bonjour à") { error("déjà connu") })
        assertEquals(" Bonjour à tous.", live.show("Bonjour à tous.") { error("déjà connu") })
        assertTrue(live.active)
    }

    @Test
    fun onlyTheRestIsAddedAfterAKey() {
        val live = LiveText()
        live.show("Bonj", empty)
        live.lock()
        assertFalse(live.active)
        assertEquals("our à", live.show("Bonjour à") { 'j' to null })
        assertEquals("our à tous", live.show("Bonjour à tous", empty))
    }

    @Test
    fun messageSentWhileSpeaking() {
        val live = LiveText()
        live.show("Bonjour à tous", empty)
        live.lock()
        // Champ vidé par l'application : pas de répétition ni d'espace en tête.
        assertEquals("", live.show("Bonjour à tous", empty))
        assertFalse(live.active)
        assertEquals("et merci", live.show("Bonjour à tous et merci", empty))
    }

    @Test
    fun changedBeginningSkipsTheSameWords() {
        assertEquals("", LiveText.rest("Oui.", "Oui"))
        assertEquals(" trois", LiveText.rest("un deux", "Un deux trois"))
    }

    @Test
    fun resetStartsOver() {
        val live = LiveText()
        live.show("Un", empty)
        live.lock()
        live.reset()
        assertEquals("Deux", live.show("Deux", empty))
    }
}
