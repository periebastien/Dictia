package app.dictia

import android.content.Context
import org.json.JSONArray

/**
 * Historique du presse-papiers et émoticônes récentes du clavier, gardés sur
 * le téléphone uniquement (préférences privées de Dictia).
 */
object Clips {
    const val MAX_CLIPS = 30
    const val MAX_RECENT_EMOJIS = 24

    /** Ajoute `item` en tête, sans doublon, en gardant `max` éléments (testé sous JVM). */
    fun push(list: List<String>, item: String, max: Int): List<String> {
        if (item.isBlank()) return list
        return (listOf(item) + list.filter { it != item }).take(max)
    }

    private fun store(context: Context) = context.getSharedPreferences("dictia_clavier", Context.MODE_PRIVATE)

    private fun load(context: Context, key: String): List<String> {
        val json = store(context).getString(key, null) ?: return emptyList()
        return runCatching {
            val array = JSONArray(json)
            List(array.length()) { array.getString(it) }
        }.getOrDefault(emptyList())
    }

    private fun save(context: Context, key: String, list: List<String>) {
        store(context).edit().putString(key, JSONArray(list).toString()).apply()
    }

    fun clips(context: Context) = load(context, "clips")

    fun addClip(context: Context, text: String) = save(context, "clips", push(clips(context), text, MAX_CLIPS))

    fun removeClip(context: Context, text: String) = save(context, "clips", clips(context) - text)

    fun clearClips(context: Context) = save(context, "clips", emptyList())

    fun recentEmojis(context: Context) = load(context, "emojis")

    fun addEmoji(context: Context, emoji: String) =
        save(context, "emojis", push(recentEmojis(context), emoji, MAX_RECENT_EMOJIS))

    /** Émoticônes proposées, par thème. */
    val EMOJIS: List<Pair<String, List<String>>> = listOf(
        "Visages" to split(
            "😀 😃 😄 😁 😆 😅 🤣 😂 🙂 😉 😊 😇 🥰 😍 🤩 😘 😋 😛 😜 🤪 😎 🤓 🧐 🤔 🤨 😐 😑 😶 🙄 😏 " +
                "😬 😌 😔 😪 😴 😷 🤒 🤕 🤢 🤮 🥵 🥶 🥴 😵 🤯 🥳 😕 😟 🙁 😮 😲 😳 🥺 😢 😭 😱 😖 😞 😓 😩 " +
                "😫 🥱 😤 😡 😠 🤬 😈 💀 💩 🤡 👻 🤖 😺 😹 😻 🙈 🙉 🙊",
        ),
        "Gestes" to split(
            "👍 👎 👌 🤌 ✌️ 🤞 🤟 🤘 🤙 👈 👉 👆 👇 ☝️ ✋ 🤚 🖐️ 👋 👏 🙌 👐 🤲 🤝 🙏 ✍️ 💪 🫶 👀 🧠 🫡",
        ),
        "Cœurs" to split("❤️ 🧡 💛 💚 💙 💜 🖤 🤍 🤎 💔 ❣️ 💕 💞 💓 💗 💖 💘 💝 💯 💢 💥 💫 💦 💤"),
        "Activités" to split(
            "🎉 🎊 🎁 🎂 🍾 🥂 🍻 ☕ 🍕 🍔 🍟 🥐 🍰 🍫 🍎 🍷 ⚽ 🏀 🎾 🚴 🏃 🧘 🪂 ⛷️ 🏔️ 🏖️ ✈️ 🚗 🏠 🌍",
        ),
        "Nature" to split("☀️ 🌤️ ⛅ 🌧️ ⛈️ ❄️ 🌈 🔥 💧 🌊 🌸 🌻 🌹 🍀 🌲 🐶 🐱 🐻 🦊 🐝 🦋 🐢"),
        "Objets" to split(
            "📱 💻 ⌨️ 🖥️ 📷 📞 📧 📩 📅 📌 📎 ✏️ 📝 📁 📊 📈 💡 🔑 🔒 💰 💶 💳 🛒 ⏰ ⌛ 🔔 🎵 🎧 🛠️ ⚙️",
        ),
        "Symboles" to split("✅ ☑️ ✔️ ❌ ❎ ⚠️ ❗ ❓ ➡️ ⬅️ ⬆️ ⬇️ 🔄 ➕ ➖ ⭐ 🌟 ✨ 🆗 🆕 🔴 🟠 🟡 🟢 🔵 🟣 ⚫ ⚪"),
    )

    private fun split(text: String) = text.split(' ').filter { it.isNotBlank() }
}
