package com.esfera.agent

import android.app.Notification
import android.os.Build
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.text.Normalizer
import java.util.Locale

class EsferaOptOutNotificationListener : NotificationListenerService() {
    // Apenas chaves de pedidos reconhecidos, para evitar repetição ao atualizar a notificação.
    private val recorded = LinkedHashSet<String>()

    override fun onListenerConnected() {
        super.onListenerConnected()
        Log.i(TAG, "Listener de notificações conectado")
    }

    override fun onNotificationPosted(sbn: StatusBarNotification) {
        // O listener nunca pode derrubar o agente (Item 70: Android 8.1 caía a cada notificação).
        try {
            handlePosted(sbn)
        } catch (t: Throwable) {
            Log.e(TAG, "Falha ao ler notificação: ${t.javaClass.simpleName}: ${t.message}")
        }
    }

    private fun handlePosted(sbn: StatusBarNotification) {
        if (sbn.packageName !in WHATSAPP_PACKAGES) return
        val notification = sbn.notification ?: return
        if ((notification.flags and Notification.FLAG_GROUP_SUMMARY) != 0) return
        val extras = notification.extras ?: return
        val title = extras.getCharSequence(Notification.EXTRA_TITLE)?.toString()?.trim().orEmpty()
        if (title.isEmpty() || ':' in title) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P && extras.getBoolean(Notification.EXTRA_IS_GROUP_CONVERSATION, false)) return
        if (!extras.getCharSequence(Notification.EXTRA_CONVERSATION_TITLE).isNullOrBlank()) return

        val pkg = sbn.packageName
        val user = sbn.user.hashCode() // UserHandle.hashCode() devolve o id do usuário Android
        val messages = extras.getParcelableArray(Notification.EXTRA_MESSAGES)
        if (messages != null) {
            val self = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P)
                extras.getParcelable<android.app.Person>(Notification.EXTRA_MESSAGING_PERSON) else null
            val ownerNumber = ownerOf(self)
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) {
                // getMessagesFromBundleArray é @hide no SDK 27: ler cada Bundle direto.
                for (item in messages) {
                    val bundle = item as? android.os.Bundle ?: continue
                    if (bundle.getCharSequence(KEY_SENDER) == null) continue // sem remetente = envio próprio
                    val text = bundle.getCharSequence(KEY_TEXT)?.toString()?.trim().orEmpty()
                    recordIfOptOut(sbn.key, title, text, bundle.getLong(KEY_TIME), pkg, user, ownerNumber)
                }
                return
            }
            for (message in Notification.MessagingStyle.Message.getMessagesFromBundleArray(messages)) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                    val sender = message.senderPerson ?: continue // null indica envio próprio
                    if (self != null && ((self.key != null && self.key == sender.key) ||
                            (self.name != null && self.name == sender.name))) continue
                } else if (message.sender == null) continue
                val text = message.text?.toString()?.trim().orEmpty()
                recordIfOptOut(sbn.key, title, text, message.timestamp, pkg, user, ownerNumber)
            }
        } else {
            // Resumos agregados e texto com prefixo de remetente são ambíguos (grupos/envios próprios).
            if (extras.getCharSequenceArray(Notification.EXTRA_TEXT_LINES) != null) return
            val text = extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()?.trim().orEmpty()
            if (':' in text) return
            recordIfOptOut(sbn.key, title, text, sbn.postTime, pkg, user, null)
        }
    }

    /** Número do dono da conta, só se parecer WhatsApp (jid ou só dígitos de 10 a 15); senão null. */
    private fun ownerOf(self: android.app.Person?): String? {
        if (self == null) return null
        for (candidate in listOf(self.key, self.uri)) {
            val value = candidate?.trim().orEmpty()
            if (value.isEmpty()) continue
            if ("@s.whatsapp.net" in value || Regex("\\d{10,15}").matches(value)) return value
        }
        return null
    }

    private fun mediaKind(text: String): String {
        val t = text.trim()
        if (MEDIA_PREFIXES.any { t.startsWith(it) } || t in MEDIA_LABELS) return "media"
        return "text"
    }

    private fun recordIfOptOut(
        notificationKey: String, title: String, text: String, timestamp: Long,
        pkg: String, user: Int, self: String?
    ) {
        if (text.isBlank()) return
        val key = "$pkg\u0000$user\u0000$notificationKey\u0000$timestamp\u0000$title\u0000$text"
        synchronized(recorded) {
            if (key in recorded) return
            try {
                val row = JSONObject().put("title", title).put("text", text)
                    .put("ts", timestamp).put("pkg", pkg).put("user", user)
                    .put("self", self ?: JSONObject.NULL).put("kind", mediaKind(text)).toString()
                File("/sdcard/esfera_optout.jsonl").appendText("$row\n", Charsets.UTF_8)
                recorded.add(key)
                if (recorded.size > 512) recorded.remove(recorded.first())
                Log.i(TAG, "Pedido de descadastro registrado")
            } catch (e: Exception) {
                Log.e(TAG, "Falha ao gravar pedido de descadastro: ${e.javaClass.simpleName}")
            }
        }
    }

    private fun isOptOut(text: String): Boolean {
        val normalized = Normalizer.normalize(text, Normalizer.Form.NFD)
            .replace(Regex("\\p{M}+"), "")
            .lowercase(Locale.ROOT)
            .replace(Regex("[^\\p{L}\\p{N}]+"), " ")
            .trim().replace(Regex("\\s+"), " ")
        if (normalized.isEmpty() || normalized.split(' ').size > 8) return false
        return normalized in PHRASES || isSairTypo(normalized)
    }

    /** "sai", "sairr", "saiiir", "siar", "sar": erro de digitação de "sair" (palavra isolada). */
    private fun isSairTypo(word: String): Boolean {
        if (word.contains(' ') || word.length < 3 || word.length > 8) return false
        val collapsed = word.replace(Regex("(.)\\1+"), "$1")
        if (collapsed == "sair") return true
        return collapsed.first() == 's' && editDistance(collapsed, "sair") <= 1
    }

    private fun editDistance(a: String, b: String): Int {
        val d = Array(a.length + 1) { IntArray(b.length + 1) }
        for (i in 0..a.length) d[i][0] = i
        for (j in 0..b.length) d[0][j] = j
        for (i in 1..a.length) for (j in 1..b.length) {
            val cost = if (a[i - 1] == b[j - 1]) 0 else 1
            d[i][j] = minOf(d[i - 1][j] + 1, d[i][j - 1] + 1, d[i - 1][j - 1] + cost)
            if (i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1]) d[i][j] = minOf(d[i][j], d[i - 2][j - 2] + 1)
        }
        return d[a.length][b.length]
    }

    companion object {
        private const val TAG = "EsferaOptOut"
        // Chaves do Bundle de Notification.MessagingStyle.Message no SDK 27.
        private const val KEY_TEXT = "text"
        private const val KEY_TIME = "time"
        private const val KEY_SENDER = "sender"
        private val WHATSAPP_PACKAGES = setOf("com.whatsapp", "com.whatsapp.w4b")
        private val MEDIA_PREFIXES = listOf("\uD83D\uDCF7", "\uD83C\uDFA4", "\uD83C\uDFA5", "\uD83D\uDCC4", "\uD83C\uDFB5")
        private val MEDIA_LABELS = setOf("Foto", "Áudio", "Vídeo", "Documento", "Figurinha", "Mensagem de voz")
        private val PHRASES = setOf(
            "sair", "parar", "pare", "stop", "cancelar", "descadastrar",
            "nao quero mais receber", "remover meu numero",
            "quero sair", "quero parar", "pode parar", "pare de enviar",
            "pare de mandar", "parar de enviar", "parar de mandar",
            "nao envie mais", "nao mande mais", "nao me envie mais mensagens",
            "nao quero receber", "nao quero receber mensagens", "nao quero mais receber mensagens", "nao quero mais mensagens",
            "cancelar mensagens", "cancelar envio", "quero cancelar", "quero me descadastrar",
            "me descadastrar", "me descadastre", "descadastre meu numero",
            "remova meu numero", "excluir meu numero", "exclua meu numero",
            "retirar meu numero", "retire meu numero", "remover numero", "remova meu contato",
            // Mesmas frases do VEXOR (packages/connectors/src/opt-out.ts) e variações curtas inequívocas
            "cancela", "descadastra", "remover", "remove", "me tira dessa lista", "me tire dessa lista",
            "me tira da lista", "me tire da lista", "tira meu numero", "tire meu numero", "nao quero mais",
            "nao quero", "nao tenho interesse", "sem interesse", "sair por favor", "por favor sair",
            "quero sair da lista", "sair da lista", "me remove", "me remova", "me exclua",
            "nao quero mais receber essas mensagens", "pare de me mandar mensagem", "parem de mandar",
            "parem de enviar", "pode tirar meu numero", "quero sair dessa lista", "sair dessa lista"
        )
    }
}
