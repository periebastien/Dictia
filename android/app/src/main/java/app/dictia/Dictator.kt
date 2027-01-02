package app.dictia

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Handler
import android.os.Looper
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors

/**
 * Une dictée complète (micro → transcription → texte prêt à taper), partagée
 * par la bulle (DictiaService) et le clavier (DictiaKeyboard). Toutes les
 * méthodes et tous les rappels s'exécutent sur le thread principal.
 *
 * `useMicService` : la bulle passe par le service de premier plan « micro » ;
 * le clavier, visible à l'écran, enregistre directement.
 */
class Dictator(
    private val context: Context,
    private val useMicService: Boolean,
    private val listener: Listener,
) {
    enum class State { IDLE, RECORDING, PROCESSING }

    interface Listener {
        fun onState(state: State)

        /** Début du texte, pendant la dictée en temps réel (texte entier à chaque fois). */
        fun onPartial(text: String) = Unit

        /** Texte final, vocabulaire appliqué ; suivi de l'état IDLE. */
        fun onText(text: String)

        /** Message à afficher ; `settings` : ouvrir l'application Dictia. */
        fun onMessage(message: String, settings: Boolean)
    }

    private val main = Handler(Looper.getMainLooper())
    private val worker = Executors.newSingleThreadExecutor()

    var state = State.IDLE
        private set

    /** Session temps réel de la dictée en cours et fréquence de capture. */
    private var session: RealtimeSession? = null
    private var rate = Audio.RATE

    /** Change à chaque dictée : un résultat d'une dictée annulée est ignoré. */
    private var generation = 0
    private var released = false

    fun toggle() {
        when (state) {
            State.IDLE -> start()
            State.RECORDING -> finish()
            State.PROCESSING -> Unit
        }
    }

    fun start() {
        if (state != State.IDLE || released) return
        if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            listener.onMessage("Autorisez le micro dans l'application Dictia.", true)
            return
        }
        val prefs = Prefs.load(context)
        if (prefs.apiKey.isBlank()) {
            listener.onMessage("Ajoutez votre clé API dans l'application Dictia.", true)
            return
        }
        generation++
        Dictation.onError = { message ->
            stopRecording()
            setState(State.IDLE)
            listener.onMessage(message, false)
        }
        val vocab = Prefs.loadVocab(context)
        // Temps réel : la connexion s'ouvre pendant que l'utilisateur parle.
        val live = if (prefs.realtime) {
            val current = generation
            runCatching {
                RealtimeSession(prefs, vocab).also {
                    // Avec une mise en forme ou une traduction, l'IA a besoin du
                    // texte entier : rien n'est affiché avant la fin.
                    if (!usesAi(prefs)) it.onPartial = { text -> partial(vocab.apply(text.trimStart()), current) }
                    it.start()
                }
            }.getOrNull()
        } else {
            null
        }
        session = live
        rate = live?.rate ?: Audio.RATE
        Dictation.begin(rate, live?.let { it::append })
        setState(State.RECORDING)
        if (useMicService) {
            try {
                context.startForegroundService(Intent(context, MicService::class.java))
            } catch (e: Exception) {
                // Service de premier plan refusé : enregistrement direct.
                Dictation.startRecorder()
            }
        } else {
            Dictation.startRecorder()
        }
        if (live == null) worker.execute { Transcriber(prefs, vocab).warmUp() }
    }

    fun finish() {
        if (state != State.RECORDING) return
        setState(State.PROCESSING)
        val pcm = Dictation.end()
        stopMicService()
        val prefs = Prefs.load(context)
        val vocab = Prefs.loadVocab(context)
        val live = session
        val rate = rate
        val current = generation
        session = null
        worker.execute {
            val result = runCatching {
                val text = live?.let { finishLive(it, prefs) } ?: Audio.trimSilence(pcm, rate)?.let {
                    Transcriber(prefs, vocab).transcribe(Audio.wav(it, rate))
                }
                text?.trim()?.takeUnless { it.isEmpty() || vocab.isPromptEcho(it) }
                    ?.let { format(it, prefs, vocab) }
            }
            main.post {
                if (released || current != generation) return@post
                result.onSuccess { text ->
                    if (text == null) {
                        listener.onMessage("Aucune parole détectée.", false)
                    } else {
                        listener.onText(text)
                    }
                }.onFailure {
                    Prefs.setProblem(context, "Transcription : ${it.message}")
                    listener.onMessage("Erreur : ${it.message}", false)
                }
                setState(State.IDLE)
            }
        }
    }

    private fun partial(text: String, current: Int) {
        main.post {
            if (!released && current == generation && state != State.IDLE) listener.onPartial(text)
        }
    }

    private fun usesAi(prefs: Prefs) =
        Formatting.style(prefs.style) != null ||
            Formatting.translateTo(prefs.writeLanguage, prefs.apiLanguage) != null

    /**
     * Texte final : vocabulaire appliqué, puis mise en forme ou traduction
     * par l'IA si elles sont choisies (texte brut si l'IA échoue).
     */
    private fun format(text: String, prefs: Prefs, vocab: Vocab): String {
        val target = Formatting.translateTo(prefs.writeLanguage, prefs.apiLanguage)
        val system = Formatting.systemPrompt(prefs.style, target, vocab.terms)
            ?: return vocab.apply(TextTools.stripShortPunctuation(text, prefs.shortTextWords))
        return try {
            vocab.apply(Rewriter(prefs).rewrite(system, vocab.apply(text)))
        } catch (e: Exception) {
            Prefs.setProblem(context, "Mise en forme : ${e.message}")
            main.post {
                if (!released) listener.onMessage("Mise en forme impossible : texte brut.", false)
            }
            vocab.apply(text)
        }
    }

    /** Abandonne la dictée en cours (micro coupé, résultat ignoré). */
    fun cancel() {
        if (state == State.IDLE) return
        generation++
        stopRecording()
        setState(State.IDLE)
    }

    fun release() {
        cancel()
        released = true
        worker.shutdown()
    }

    private fun stopRecording() {
        Dictation.end()
        stopMicService()
        session?.cancel()
        session = null
    }

    private fun stopMicService() {
        if (useMicService) context.stopService(Intent(context, MicService::class.java))
    }

    private fun setState(newState: State) {
        state = newState
        listener.onState(newState)
    }

    /** Texte du mode temps réel, ou null pour repasser en mode standard. */
    private fun finishLive(live: RealtimeSession, prefs: Prefs): String? = try {
        live.finish()
    } catch (e: Exception) {
        live.cancel()
        val cause = (e as? ExecutionException)?.cause ?: e
        Prefs.setProblem(context, "Temps réel (${prefs.realtimeModel}) : ${cause.message}")
        main.post {
            if (!released) listener.onMessage("Temps réel indisponible : envoi classique. Détail dans l'application.", false)
        }
        null
    }
}
