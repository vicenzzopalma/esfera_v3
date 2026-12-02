package com.esfera.agent.typing

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyboardGeometryTest {

    private val kbBounds720 = IntRect(0, 1020, 720, 1560)

    @Test
    fun teclado_sob_a_barra_de_navegacao_termina_no_topo_da_barra() {
        // Ap11 (Realme Android 16, 720x1600) 02/12, navegação por 3 botões.
        val ime = IntRect(0, 936, 720, 1600)
        val statusBar = IntRect(0, 0, 720, 80)
        val navBar = IntRect(0, 1504, 720, 1600)
        assertEquals(IntRect(0, 936, 720, 1504),
            KeyboardGeometry.clipKeyboardAboveNavigation(ime, listOf(statusBar, navBar), 1600, 0))
        // Mesmo aparelho em gestos: sem janela da barra; o teclado desenha a faixa de 96 px.
        assertEquals(IntRect(0, 936, 720, 1504),
            KeyboardGeometry.clipKeyboardAboveNavigation(ime, listOf(statusBar), 1600, 96))
        // Android antigo: o teclado já termina acima da barra; nada muda.
        val old = IntRect(0, 1020, 720, 1504)
        assertEquals(old, KeyboardGeometry.clipKeyboardAboveNavigation(old, listOf(statusBar, navBar), 1600, 96))
        // Teclado acima do fim da tela, sem barra por cima: nada muda.
        assertEquals(kbBounds720, KeyboardGeometry.clipKeyboardAboveNavigation(kbBounds720, emptyList(), 1600, 96))
        // Janela estreita (bolha, botão flutuante) não corta.
        assertEquals(ime, KeyboardGeometry.clipKeyboardAboveNavigation(ime, listOf(IntRect(600, 1500, 700, 1600)), 1600, 0))
        // Corte que deixaria o teclado com menos de 160 px mantém o original.
        val tiny = IntRect(0, 1450, 720, 1600)
        assertEquals(tiny, KeyboardGeometry.clipKeyboardAboveNavigation(tiny, listOf(navBar), 1600, 0))
    }

    @Test
    fun quebra_de_linha_no_whatsapp_entra_pelo_campo_e_nao_vira_espaco() {
        assertTrue(KeyboardGeometry.isLineBreakGrapheme("\n"))
        assertTrue(KeyboardGeometry.isLineBreakGrapheme("\r\n"))
        assertTrue(KeyboardGeometry.isLineBreakGrapheme("\r"))
        assertFalse(KeyboardGeometry.isLineBreakGrapheme(" "))
        assertFalse(KeyboardGeometry.isLineBreakGrapheme("a"))
        assertTrue(KeyboardGeometry.lineBreakViaField("com.whatsapp"))
        assertTrue(KeyboardGeometry.lineBreakViaField("com.whatsapp.w4b"))
        assertFalse(KeyboardGeometry.lineBreakViaField("com.android.chrome"))
        assertFalse(KeyboardGeometry.lineBreakViaField(null))
    }

    @Test
    fun detecta_familias_de_teclado_por_pacote() {
        assertEquals(KeyboardFamily.GBOARD, KeyboardGeometry.detectKeyboardFamily("com.google.android.inputmethod.latin"))
        assertEquals(KeyboardFamily.SAMSUNG, KeyboardGeometry.detectKeyboardFamily("com.samsung.android.honeyboard"))
        assertEquals(KeyboardFamily.SAMSUNG, KeyboardGeometry.detectKeyboardFamily("com.sec.android.inputmethod"))
        assertEquals(KeyboardFamily.SWIFTKEY, KeyboardGeometry.detectKeyboardFamily("com.touchtype.swiftkey"))
        assertEquals(KeyboardFamily.AOSP, KeyboardGeometry.detectKeyboardFamily("com.android.inputmethod.latin"))
        assertEquals(KeyboardFamily.GENERIC, KeyboardGeometry.detectKeyboardFamily("com.custom.keyboard"))
        assertEquals(KeyboardFamily.GENERIC, KeyboardGeometry.detectKeyboardFamily(null))
    }

    @Test
    fun classifica_emojis_e_preserva_acentos_e_pontuacao() {
        assertTrue(KeyboardGeometry.isEmojiGrapheme("😊"))
        assertTrue(KeyboardGeometry.isEmojiGrapheme("👩🏽‍💻"))
        assertTrue(KeyboardGeometry.isEmojiGrapheme("🇧🇷"))
        assertTrue(KeyboardGeometry.isEmojiGrapheme("☀️"))

        for (nonEmoji in listOf("a", "Z", "ç", "Ç", "á", "ã", "ê", "ô", "0", "9", ",", ".", "!", "?", "@", " ")) {
            assertFalse("Nao deveria ser emoji: $nonEmoji", KeyboardGeometry.isEmojiGrapheme(nonEmoji))
        }
    }

    @Test
    fun calcula_grade_gboard_4_fileiras_720x1600_sem_sobreposicao() {
        val area = KeyboardGeometry.resolveKeyAreaBounds(kbBounds720, emptyList(), KeyboardFamily.GBOARD)
        val cal = KeyboardCalibration(
            keyboardBounds = kbBounds720,
            keyAreaBounds = area,
            hasNumberRow = false,
            hasCedillaKey = false,
            family = KeyboardFamily.GBOARD
        )

        val q = KeyboardGeometry.computeCharKeyRect('q', KeyboardLayer.ALPHA, cal)!!
        val p = KeyboardGeometry.computeCharKeyRect('p', KeyboardLayer.ALPHA, cal)!!
        val a = KeyboardGeometry.computeCharKeyRect('a', KeyboardLayer.ALPHA, cal)!!
        val l = KeyboardGeometry.computeCharKeyRect('l', KeyboardLayer.ALPHA, cal)!!
        val z = KeyboardGeometry.computeCharKeyRect('z', KeyboardLayer.ALPHA, cal)!!
        val m = KeyboardGeometry.computeCharKeyRect('m', KeyboardLayer.ALPHA, cal)!!
        val shift = KeyboardGeometry.computeSpecialKeyRect(SpecialKey.SHIFT, cal)
        val bs = KeyboardGeometry.computeSpecialKeyRect(SpecialKey.BACKSPACE, cal)
        val sym = KeyboardGeometry.computeSpecialKeyRect(SpecialKey.SYMBOLS_TOGGLE, cal)
        val space = KeyboardGeometry.computeSpecialKeyRect(SpecialKey.SPACE, cal)
        val period = KeyboardGeometry.computeSpecialKeyRect(SpecialKey.PERIOD, cal)

        val all = listOf(q, p, a, l, z, m, shift, bs, sym, space, period)
        for (r in all) {
            assertTrue("Rect fora da largura: $r", r.left >= area.left && r.right <= area.right)
            assertTrue("Rect fora da altura: $r", r.top >= area.top && r.bottom <= area.bottom)
            assertTrue("Rect invalido: $r", r.isValid())
        }

        assertTrue(q.right <= p.left)
        assertTrue(a.right <= l.left)
        assertTrue(shift.right <= z.left)
        assertTrue(z.right <= m.left)
        assertTrue(m.right <= bs.left)
        assertTrue(sym.right <= space.left)
        assertTrue(space.right <= period.left)

        assertTrue(q.bottom <= a.top)
        assertTrue(a.bottom <= z.top)
        assertTrue(z.bottom <= space.top)
    }

    @Test
    fun calcula_grade_5_fileiras_com_numeros_e_cedilha_1080x2400() {
        val kb = IntRect(0, 1480, 1080, 2320)
        val area = KeyboardGeometry.resolveKeyAreaBounds(kb, emptyList(), KeyboardFamily.SAMSUNG)
        val cal = KeyboardCalibration(
            keyboardBounds = kb,
            keyAreaBounds = area,
            hasNumberRow = true,
            hasCedillaKey = true,
            family = KeyboardFamily.SAMSUNG
        )

        assertEquals(KeyboardLayer.ALPHA, KeyboardGeometry.requiredLayerFor('5', cal))
        assertEquals(KeyboardLayer.ALPHA, KeyboardGeometry.requiredLayerFor('ç', cal))
        assertEquals(KeyboardLayer.ALPHA, KeyboardGeometry.requiredLayerFor('Ç', cal))

        val one = KeyboardGeometry.computeCharKeyRect('1', KeyboardLayer.ALPHA, cal)!!
        val zero = KeyboardGeometry.computeCharKeyRect('0', KeyboardLayer.ALPHA, cal)!!
        val q = KeyboardGeometry.computeCharKeyRect('q', KeyboardLayer.ALPHA, cal)!!
        val l = KeyboardGeometry.computeCharKeyRect('l', KeyboardLayer.ALPHA, cal)!!
        val cedilla = KeyboardGeometry.computeCharKeyRect('ç', KeyboardLayer.ALPHA, cal)!!

        assertTrue(one.right <= zero.left)
        assertTrue(one.bottom <= q.top)
        assertTrue(q.bottom <= cedilla.top)
        assertTrue(l.right <= cedilla.left)
        assertEquals(area.right, cedilla.right)
    }

    @Test
    fun resolve_key_area_usa_keyboard_body_ou_header_quando_disponivel() {
        val body = IntRect(0, 1110, 720, 1550)
        val nodesWithBody = listOf(
            KeyNodeInfo("", "", "com.google.android.inputmethod.latin:id/keyboard_body", body)
        )
        assertEquals(body, KeyboardGeometry.resolveKeyAreaBounds(kbBounds720, nodesWithBody, KeyboardFamily.GBOARD))

        val header = IntRect(0, 1020, 720, 1100)
        val nodesWithHeader = listOf(
            KeyNodeInfo("", "", "com.google.android.inputmethod.latin:id/keyboard_header", header)
        )
        val resolvedFromHeader = KeyboardGeometry.resolveKeyAreaBounds(kbBounds720, nodesWithHeader, KeyboardFamily.GBOARD)
        assertEquals(1100, resolvedFromHeader.top)
        assertTrue(resolvedFromHeader.bottom <= kbBounds720.bottom)
    }

    @Test
    fun jitter_nunca_sai_da_area_segura_da_tecla() {
        val rect = IntRect(100, 1200, 172, 1300)
        for (sample in listOf(-1f, -0.5f, 0f, 0.5f, 1f, -5f, 5f)) {
            val pt = KeyboardGeometry.jitteredTouchPoint(rect) { sample }
            assertTrue(pt.x >= rect.left + 2f && pt.x <= rect.right - 2f)
            assertTrue(pt.y >= rect.top + 2f && pt.y <= rect.bottom - 2f)
        }
    }

    @Test
    fun accent_spec_cobre_todas_vogais_e_cedilha_ptbr() {
        val lower = "áàâãäéèêëíìîïóòôõöúùûüç"
        val upper = "ÁÀÂÃÄÉÈÊËÍÌÎÏÓÒÔÕÖÚÙÛÜÇ"
        for (c in lower) {
            val spec = KeyboardGeometry.accentSpecFor(c)
            assertNotNull("Falta accentSpec para $c", spec)
            assertFalse(spec!!.upper)
            assertTrue(spec.candidateSlots.isNotEmpty())
        }
        for (c in upper) {
            val spec = KeyboardGeometry.accentSpecFor(c)
            assertNotNull("Falta accentSpec para $c", spec)
            assertTrue(spec!!.upper)
            assertTrue(spec.candidateSlots.isNotEmpty())
        }
        assertNull(KeyboardGeometry.accentSpecFor('a'))
        assertNull(KeyboardGeometry.accentSpecFor('z'))
    }

    @Test
    fun accent_drag_target_respeita_limites_da_janela_do_teclado() {
        val qRect = IntRect(0, 1100, 72, 1200)
        val pRect = IntRect(648, 1100, 720, 1200)
        val leftDrag = KeyboardGeometry.accentDragTarget(qRect, -3, kbBounds720)
        val rightDrag = KeyboardGeometry.accentDragTarget(pRect, 3, kbBounds720)

        assertTrue(leftDrag.x >= kbBounds720.left + 12f)
        assertTrue(leftDrag.y >= kbBounds720.top + 8f && leftDrag.y <= kbBounds720.bottom - 8f)
        assertTrue(rightDrag.x <= kbBounds720.right - 12f)
        assertTrue(rightDrag.y >= kbBounds720.top + 8f && rightDrag.y <= kbBounds720.bottom - 8f)
    }

    @Test
    fun digito_no_gboard_escolhe_a_estrategia_pelo_teclado_aberto() {
        val k = IntRect(0, 0, 60, 80)
        val letras = ('a'..'z').associate { it.toString() to k }
        val digitos = ('0'..'9').associate { it.toString() to k }
        fun e(keys: Map<String, IntRect>, numRow: Boolean) = KeyboardGeometry.gboardDigitStrategy(keys, '5', numRow)
        // Linha de números anunciada nos nós: toca o nó, camada de letras.
        assertEquals(KeyboardGeometry.GboardDigitStrategy.NODE, e(letras + digitos, false))
        // Gboard voltou para "prime" (letras sem dígitos): reabre a camada de símbolos.
        assertEquals(KeyboardGeometry.GboardDigitStrategy.TOGGLE_SYMBOLS, e(letras + ("symbols" to k), false))
        // Camada de símbolos aberta: toca o nó do dígito.
        assertEquals(KeyboardGeometry.GboardDigitStrategy.NODE, e(digitos + ("alpha" to k), false))
        // Sem nós de tecla: linha de números calibrada usa a geometria da camada de letras.
        assertEquals(KeyboardGeometry.GboardDigitStrategy.NUMBER_ROW_GEOMETRY, e(emptyMap(), true))
        assertEquals(KeyboardGeometry.GboardDigitStrategy.LEGACY, e(emptyMap(), false))
    }

    @Test
    fun linha_de_numeros_poe_o_digito_na_primeira_fileira_sem_trocar_de_camada() {
        val cal = KeyboardCalibration(kbBounds720, IntRect(0, 1060, 720, 1500), true, false, KeyboardFamily.GBOARD)
        assertEquals(KeyboardLayer.ALPHA, KeyboardGeometry.requiredLayerFor('5', cal))
        val cinco = KeyboardGeometry.computeCharKeyRect('5', KeyboardLayer.ALPHA, cal)!!
        val t = KeyboardGeometry.computeCharKeyRect('t', KeyboardLayer.ALPHA, cal)!!
        assertEquals(t.centerX, cinco.centerX)
        assertTrue(cinco.centerY < t.centerY)
    }

    @Test
    fun maiuscula_depois_de_emoji_alterna_o_shift_entre_correcoes() {
        assertTrue(KeyboardGeometry.tapShiftOnCaseFix(0))
        assertFalse(KeyboardGeometry.tapShiftOnCaseFix(1))
        assertTrue(KeyboardGeometry.tapShiftOnCaseFix(2))
    }

    @Test
    fun campo_recriado_pelo_whatsapp_continua_o_mesmo_campo() {
        val id = "com.whatsapp:id/search_input"
        assertTrue(KeyboardGeometry.sameTypingField("com.whatsapp", id, "com.whatsapp", id))
        assertFalse(KeyboardGeometry.sameTypingField("com.whatsapp", id, "com.whatsapp", "com.whatsapp:id/entry"))
        assertFalse(KeyboardGeometry.sameTypingField("com.whatsapp", id, "com.android.chrome", id))
        assertTrue(KeyboardGeometry.sameTypingField("com.whatsapp", null, "com.whatsapp", null))
        assertFalse(KeyboardGeometry.sameTypingField(null, null, null, null))
    }
}
