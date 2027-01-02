package app.dictia

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class FormattingTest {
    @Test
    fun rawTextNeedsNoAi() {
        assertNull(Formatting.systemPrompt("", null, listOf("Dictia")))
        assertNull(Formatting.systemPrompt("inconnu", null, emptyList()))
    }

    @Test
    fun translationOnlyWhenTheLanguageDiffers() {
        assertNull(Formatting.translateTo("", "fr"))
        assertNull(Formatting.translateTo("fr", "fr"))
        assertEquals("en", Formatting.translateTo("en", "fr"))
        assertEquals("en", Formatting.translateTo("en", ""))
    }

    @Test
    fun styleAndTranslationInOnePrompt() {
        val translate = Formatting.systemPrompt("", "en", listOf("Dictia"))!!
        assertTrue(translate.startsWith("Traduis le texte en anglais."))
        assertTrue(translate.contains("Dictia"))

        val both = Formatting.systemPrompt("court", "es", emptyList())!!
        assertTrue(both.startsWith("Rends le texte plus court"))
        assertTrue(both.contains("Écris le résultat en espagnol."))

        val style = Formatting.systemPrompt("amical", null, emptyList())!!
        assertTrue(style.contains("Garde la langue du texte."))
    }

    @Test
    fun languagesListIsCleaned() {
        assertEquals(listOf("fr", "en", "de"), Formatting.parseLanguages("de, EN,fr,xx,fr"))
    }

    @Test
    fun fastReasoningForGpt5() {
        assertEquals("none", Formatting.fastReasoning("gpt-5.4-mini"))
        assertNull(Formatting.fastReasoning("mistral-small-latest"))
    }
}
