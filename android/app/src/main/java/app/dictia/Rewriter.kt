package app.dictia

import org.json.JSONArray
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL

/** Mise en forme ou traduction par `POST {base}/chat/completions` (OpenAI ou Mistral). */
class Rewriter(private val prefs: Prefs) {
    fun rewrite(system: String, text: String): String {
        val model = Formatting.model(prefs.isMistral)
        val body = JSONObject()
            .put("model", model)
            .put(
                "messages",
                JSONArray()
                    .put(JSONObject().put("role", "system").put("content", system))
                    .put(JSONObject().put("role", "user").put("content", text)),
            )
        Formatting.fastReasoning(model)?.let { body.put("reasoning_effort", it) }
        val bytes = body.toString().toByteArray(Charsets.UTF_8)

        val c = URL(prefs.baseUrl + "/chat/completions").openConnection() as HttpURLConnection
        c.connectTimeout = 10_000
        c.readTimeout = 30_000
        c.requestMethod = "POST"
        c.doOutput = true
        c.setFixedLengthStreamingMode(bytes.size)
        c.setRequestProperty("Authorization", "Bearer ${prefs.apiKey}")
        c.setRequestProperty("Content-Type", "application/json")
        c.outputStream.use { it.write(bytes) }

        val code = c.responseCode
        val answer = (if (code in 200..299) c.inputStream else c.errorStream)
            ?.use { it.readBytes().toString(Charsets.UTF_8) }.orEmpty()
        if (code !in 200..299) throw IllegalStateException("API $code : ${answer.take(200)}")
        val out = JSONObject(answer).getJSONArray("choices").getJSONObject(0)
            .getJSONObject("message").optString("content").trim()
        if (out.isEmpty()) throw IllegalStateException("réponse vide")
        return out
    }
}
