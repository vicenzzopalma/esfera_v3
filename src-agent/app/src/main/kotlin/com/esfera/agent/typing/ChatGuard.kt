package com.esfera.agent.typing

/**
 * Trava da conversa (incidente de 30/11): antes da 1ª tecla de uma mensagem, o agente só digita se
 * o cabeçalho do WhatsApp PROVAR que a conversa aberta é a do número alvo (`expect`). Mesma regra do
 * Desktop (adb_manager.rs, prove_target_chat): o cabeçalho mostra o próprio número ou o contato
 * temporário "Esfera <número>". Grupo, outro número, contato com nome, cabeçalho ausente: recusa.
 *
 * Pura (sem Android) para teste em JVM: recebe os nós do WhatsApp já lidos da tela.
 */
object ChatGuard {

    data class Node(val viewId: String, val text: String, val description: String)

    private val WHATSAPP = listOf("com.whatsapp", "com.whatsapp.w4b")
    private val GROUP_DESCRIPTIONS = setOf("group info", "dados do grupo", "info. del grupo", "información del grupo")

    fun isWhatsAppPackage(pkg: String?): Boolean = pkg != null && pkg in WHATSAPP

    private fun id(node: Node): String? = WHATSAPP.firstNotNullOfOrNull { p ->
        node.viewId.removePrefix("$p:id/").takeIf { it != node.viewId }
    }

    /** Tira marcas invisíveis de direção/largura zero que o WhatsApp põe em volta do número. */
    fun stripFormat(s: String): String = s.filterNot { c ->
        val code = c.code
        code == 0xAD || code == 0x61C || code == 0x180E || code == 0xFEFF ||
            code in 0x200B..0x200F || code in 0x202A..0x202E || code in 0x2060..0x2064 || code in 0x2066..0x206F
    }

    /** Dígitos que o cabeçalho prova, ou null quando ele mostra um nome. */
    fun headerNumber(label: String): String? {
        val clean = stripFormat(label).trim().split(Regex("\\s+")).joinToString(" ")
        val number = clean.removePrefix("Esfera ")
        val digits = number.filter { it.isDigit() }
        val onlyNumber = number.all { it.isDigit() || it in " +-()." }
        return if (digits.length >= 8 && onlyNumber) digits else null
    }

    /** Mesma equivalência do Desktop (Database::opt_out_key): DDD + 8 dígitos, com ou sem DDI e nono dígito. */
    fun phoneKey(phone: String): String {
        val d = phone.filter { it.isDigit() }.trimStart('0')
        val local = if ((d.length == 12 || d.length == 13) && d.startsWith("55")) d.substring(2) else d
        return if (local.length == 11 && local[2] == '9') local.substring(0, 2) + local.substring(3) else local
    }

    fun isGroup(nodes: List<Node>): Boolean = nodes.any { n ->
        val rid = id(n) ?: return@any false
        val text = n.text.lowercase()
        rid == "group_participants" || rid == "group_info" || rid == "community_name" || rid == "parent_group_name" ||
            n.description.lowercase() in GROUP_DESCRIPTIONS ||
            (rid != "message_text" && GROUP_DESCRIPTIONS.any { text.contains("para $it") || text.contains("for $it") })
    }

    /** null = conversa provada; senão o motivo da recusa (vai para o logcat "TYPED <id> FAIL conversa_errada ..."). */
    fun check(nodes: List<Node>, expect: String): String? {
        val wanted = phoneKey(expect)
        if (wanted.isEmpty()) return "alvo_invalido"
        if (nodes.isEmpty()) return "tela_ilegivel"
        if (isGroup(nodes)) return "grupo"
        val headers = nodes.filter { id(it) == "conversation_contact_name" || id(it) == "conversation_name" }
        if (headers.isEmpty()) return "cabecalho_ausente"
        for (h in headers) {
            val digits = headerNumber(h.text) ?: return "contato_com_nome"
            if (phoneKey(digits) != wanted) return "outro_numero"
        }
        return null
    }
}
