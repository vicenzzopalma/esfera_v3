package com.esfera.agent.typing

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class ChatGuardTest {

    private val alvo = "5575988052539"

    private fun conversa(cabecalho: String, subtitulo: String = "online", pkg: String = "com.whatsapp") = listOf(
        ChatGuard.Node("$pkg:id/back", "", "Voltar"),
        ChatGuard.Node("$pkg:id/conversation_contact_name", cabecalho, ""),
        ChatGuard.Node("$pkg:id/conversation_contact_status", subtitulo, ""),
        ChatGuard.Node("$pkg:id/message_text", "Bom dia, quem fala?", ""),
        ChatGuard.Node("$pkg:id/entry", "Mensagem", ""),
    )

    @Test
    fun numero_alvo_provado_passa() {
        assertNull(ChatGuard.check(conversa("‪+55 75 98805-2539‬"), alvo))
        assertNull(ChatGuard.check(conversa("‎+55 75 8805-2539‎"), alvo))
        assertNull(ChatGuard.check(conversa("Esfera 75988052539"), alvo))
        assertNull(ChatGuard.check(conversa("Esfera 5575988052539", pkg = "com.whatsapp.w4b"), alvo))
        assertNull(ChatGuard.check(conversa("‪+55 55 99999-8888‬"), "55999998888"))
    }

    @Test
    fun grupo_aberto_recusa() {
        assertEquals("grupo", ChatGuard.check(conversa("Tecnoponto x Realess Cobrança Geral", "toque aqui para dados do grupo"), alvo))
        assertEquals("grupo", ChatGuard.check(conversa("‪+55 75 98805-2539‬", "tap here for group info"), alvo))
        assertEquals("contato_com_nome", ChatGuard.check(conversa("Tecnoponto x Realess Cobrança Geral", ""), alvo))
        val porDescricao = conversa("Família") + ChatGuard.Node("com.whatsapp:id/x", "", "Dados do grupo")
        assertEquals("grupo", ChatGuard.check(porDescricao, alvo))
    }

    @Test
    fun outra_conversa_aberta_recusa() {
        assertEquals("contato_com_nome", ChatGuard.check(conversa("YASMIN BACKOFFICE 8504"), alvo))
        assertEquals("outro_numero", ChatGuard.check(conversa("‪+55 11 98805-2539‬"), alvo))
        assertEquals("outro_numero", ChatGuard.check(conversa("Esfera 5511988052539"), alvo))
    }

    @Test
    fun busca_que_falhou_sem_conversa_recusa() {
        // Lista de conversas (sem cabeçalho de conversa) ou tela vazia.
        val lista = listOf(
            ChatGuard.Node("com.whatsapp:id/conversations_row_contact_name", "Tecnoponto x Realess Cobrança Geral", ""),
            ChatGuard.Node("com.whatsapp:id/search_input", "5575988052539", ""),
        )
        assertEquals("cabecalho_ausente", ChatGuard.check(lista, alvo))
        assertEquals("tela_ilegivel", ChatGuard.check(emptyList(), alvo))
        assertEquals("alvo_invalido", ChatGuard.check(conversa("Esfera 5575988052539"), ""))
    }

    @Test
    fun mensagem_da_conversa_nao_vira_grupo() {
        val nodes = conversa("Esfera 5575988052539") +
            ChatGuard.Node("com.whatsapp:id/message_text", "toque aqui para dados do grupo", "")
        assertNull(ChatGuard.check(nodes, alvo))
    }
}
