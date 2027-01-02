package app.dictia

import org.junit.Assert.assertEquals
import org.junit.Test

class KeyLayoutTest {
    @Test
    fun everyRowIsTenUnitsWide() {
        for (page in KeyLayout.Page.values()) {
            for (row in KeyLayout.rows(page)) {
                assertEquals("$page", 10f, row.sumOf { it.width.toDouble() }.toFloat(), 0.001f)
            }
        }
    }

    @Test
    fun azertyLetters() {
        val first = KeyLayout.rows(KeyLayout.Page.LETTERS)[0].joinToString("") { it.label }
        assertEquals("azertyuiop", first)
    }

    @Test
    fun accentsFollowTheCase() {
        assertEquals(listOf("é", "è", "ê", "ë"), KeyLayout.variants("e"))
        assertEquals(listOf("É", "È", "Ê", "Ë"), KeyLayout.variants("E"))
        assertEquals(listOf("Ç"), KeyLayout.variants("C"))
        assertEquals(emptyList<String>(), KeyLayout.variants("z"))
    }

    @Test
    fun shiftOnceThenLocked() {
        val shift = KeyLayout.Shift()
        shift.tap(1000)
        assertEquals(KeyLayout.Shift.State.ONCE, shift.state)
        assertEquals("A", shift.apply("a"))
        shift.typed()
        assertEquals(KeyLayout.Shift.State.OFF, shift.state)

        shift.tap(2000)
        shift.tap(2100)
        assertEquals(KeyLayout.Shift.State.LOCKED, shift.state)
        shift.typed()
        shift.auto(false)
        assertEquals(KeyLayout.Shift.State.LOCKED, shift.state)
        shift.tap(3000)
        assertEquals(KeyLayout.Shift.State.OFF, shift.state)

        shift.tap(4000)
        shift.tap(5000)
        assertEquals(KeyLayout.Shift.State.OFF, shift.state)
        shift.auto(true)
        assertEquals(KeyLayout.Shift.State.ONCE, shift.state)
    }
}
