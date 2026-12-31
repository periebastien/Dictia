package app.dictia

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ClipsTest {
    @Test
    fun newestFirstWithoutDuplicates() {
        var list = emptyList<String>()
        list = Clips.push(list, "a", 3)
        list = Clips.push(list, "b", 3)
        list = Clips.push(list, "a", 3)
        assertEquals(listOf("a", "b"), list)
        list = Clips.push(list, "c", 3)
        list = Clips.push(list, "d", 3)
        assertEquals(listOf("d", "c", "a"), list)
        assertEquals(list, Clips.push(list, "  ", 3))
    }

    @Test
    fun emojisAreSplit() {
        for ((name, emojis) in Clips.EMOJIS) {
            assertTrue(name, emojis.isNotEmpty())
            assertTrue(name, emojis.none { it.contains(' ') })
        }
    }
}
