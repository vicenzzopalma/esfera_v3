package com.esfera.agent.typing

import kotlin.math.min

/**
 * Retângulo inteiro em coordenadas absolutas de tela, puro JVM (sem android.graphics.Rect)
 * para permitir validação determinística por testes unitários.
 */
data class IntRect(
    val left: Int,
    val top: Int,
    val right: Int,
    val bottom: Int
) {
    val width: Int get() = right - left
    val height: Int get() = bottom - top
    val centerX: Int get() = (left + right) / 2
    val centerY: Int get() = (top + bottom) / 2

    fun isValid(): Boolean = width > 0 && height > 0
}

data class TouchPoint(val x: Float, val y: Float)

enum class KeyboardFamily {
    GBOARD,
    SAMSUNG,
    SWIFTKEY,
    AOSP,
    GENERIC
}

enum class KeyboardLayer {
    ALPHA,
    SYMBOLS_1,
    SYMBOLS_2
}

enum class SpecialKey {
    SHIFT,
    BACKSPACE,
    SPACE,
    SYMBOLS_TOGGLE,
    ALPHA_TOGGLE,
    SYMBOLS_MORE,
    ENTER,
    COMMA,
    PERIOD
}

data class KeyNodeInfo(
    val text: String,
    val contentDesc: String,
    val viewId: String,
    val bounds: IntRect
)

data class KeyboardCalibration(
    val keyboardBounds: IntRect,
    val keyAreaBounds: IntRect,
    val hasNumberRow: Boolean,
    val hasCedillaKey: Boolean,
    val family: KeyboardFamily,
    val symbolLayoutVariant: Int = 0
)

data class AccentSpec(
    val baseChar: Char,
    val upper: Boolean,
    val candidateSlots: List<Int>
)

object KeyboardGeometry {

    private const val ROW_QWERTY = "qwertyuiop"
    private const val ROW_ASDF_9 = "asdfghjkl"
    private const val ROW_ASDF_10_CEDILLA = "asdfghjklç"
    private const val ROW_ZXCV = "zxcvbnm"

    private const val ROW_DIGITS = "1234567890"
    private const val ROW_SYM1_GBOARD = "@#\$_&-+()/"
    private const val ROW_SYM1_ALT = "@#\$%&-+()/"
    private const val ROW_SYM1_ROW2 = "*\"':;!?"

    private const val ROW_SYM2_ROW0 = "~`|•√π÷×§Δ"
    private const val ROW_SYM2_ROW1 = "£¢€¥^°={}\\"
    private const val ROW_SYM2_ROW2 = "%©®™✓[]"

    private val KEY_BODY_MARKERS = listOf(
        "keyboard_body",
        "keyboard_input_area",
        "soft_keyboard_view",
        "input_area",
        "keyboard_area"
    )

    private val HEADER_STRIP_MARKERS = listOf(
        "keyboard_header",
        "suggestion_strip",
        "strip",
        "toolbar",
        "candidate"
    )

    fun detectKeyboardFamily(imePackage: String?): KeyboardFamily {
        val pkg = imePackage?.lowercase()?.trim().orEmpty()
        return when {
            pkg.contains("google.android.inputmethod") -> KeyboardFamily.GBOARD
            pkg.contains("honeyboard") || pkg.contains("sec.android.inputmethod") -> KeyboardFamily.SAMSUNG
            pkg.contains("swiftkey") -> KeyboardFamily.SWIFTKEY
            pkg.contains("android.inputmethod.latin") -> KeyboardFamily.AOSP
            else -> KeyboardFamily.GENERIC
        }
    }

    /** Quebra de linha (\n, \r ou \r\n): vira uma única linha nova no campo. */
    fun isLineBreakGrapheme(grapheme: String): Boolean =
        grapheme == "\n" || grapheme == "\r" || grapheme == "\r\n"

    /**
     * No WhatsApp a tecla Enter pode ser "Enviar" (opção "Enter é enviar") e mandaria a carta
     * pela metade: lá a quebra entra pelo campo (ACTION_SET_TEXT com "\n" no fim), sem tocar o
     * Enter. Nos demais apps, tecla Enter.
     */
    fun lineBreakViaField(targetPackage: String?): Boolean =
        targetPackage != null && targetPackage.startsWith("com.whatsapp")

    fun isEmojiGrapheme(grapheme: String): Boolean {
        if (grapheme.isEmpty()) return false
        var i = 0
        while (i < grapheme.length) {
            val cp = grapheme.codePointAt(i)
            i += Character.charCount(cp)
            val isEmojiCp = cp >= 0x1F000 ||
                (cp in 0x2600..0x27BF) ||
                (cp in 0x2300..0x23FF) ||
                (cp in 0x2B00..0x2BFF) ||
                cp == 0xFE0F ||
                cp == 0x200D ||
                (cp in 0x1F1E6..0x1F1FF)
            if (isEmojiCp) return true
        }
        return false
    }

    fun accentSpecFor(ch: Char): AccentSpec? {
        val upper = ch.isUpperCase()
        return when (ch.lowercaseChar()) {
            'á' -> AccentSpec('a', upper, listOf(0, 1, -1, 2))
            'ã' -> AccentSpec('a', upper, listOf(1, 2, -1, 3, 0))
            'â' -> AccentSpec('a', upper, listOf(2, 1, 3, -1, 0))
            'à' -> AccentSpec('a', upper, listOf(3, -1, 2, 1, 0))
            'ä' -> AccentSpec('a', upper, listOf(4, 3, -1, 2, 1, 0))

            'é' -> AccentSpec('e', upper, listOf(0, 1, -1))
            'ê' -> AccentSpec('e', upper, listOf(1, 2, -1, 0))
            'è' -> AccentSpec('e', upper, listOf(2, -1, 1, 0))
            'ë' -> AccentSpec('e', upper, listOf(3, 2, -1, 1, 0))

            'í' -> AccentSpec('i', upper, listOf(0, 1, -1))
            'ì' -> AccentSpec('i', upper, listOf(-1, 1, 2, 0))
            'î' -> AccentSpec('i', upper, listOf(-2, 1, -1, 2, 0))
            'ï' -> AccentSpec('i', upper, listOf(-3, 2, -1, 1, 0))

            'ó' -> AccentSpec('o', upper, listOf(0, -1, 1))
            'ô' -> AccentSpec('o', upper, listOf(-1, 1, -2, 2, 0))
            'õ' -> AccentSpec('o', upper, listOf(-2, -1, 1, 2, 0))
            'ò' -> AccentSpec('o', upper, listOf(-3, -2, -1, 1, 0))
            'ö' -> AccentSpec('o', upper, listOf(-4, -3, -2, -1, 1, 0))

            'ú' -> AccentSpec('u', upper, listOf(0, -1, 1))
            'ù' -> AccentSpec('u', upper, listOf(-1, 1, -2, 0))
            'û' -> AccentSpec('u', upper, listOf(-2, 1, -1, 0))
            'ü' -> AccentSpec('u', upper, listOf(-1, 1, 0))

            'ç' -> AccentSpec('c', upper, listOf(0, 1, -1))
            else -> null
        }
    }

    /**
     * Item 78 (02/12, Ap11 Realme Android 16): a janela do teclado vai até o fim da tela e a barra de
     * navegação fica por cima dela (1504-1600 de 1600). A grade punha a última fileira em cima da barra:
     * a vírgula tocava em "recentes" e o espaço em "início". Corta o fim do teclado:
     * - no topo de uma janela do sistema (barra de navegação) que cobre o fim do teclado;
     * - sem essa janela (navegação por gestos, o próprio teclado desenha a faixa da barra), quando o
     *   teclado chega ao fim da tela, desconta `imeNavStripPx` (altura da faixa; 0 = não desconta).
     * Resultado baixo demais (< 160 px) mantém o original.
     */
    fun clipKeyboardAboveNavigation(
        kb: IntRect,
        systemWindows: List<IntRect>,
        screenBottom: Int,
        imeNavStripPx: Int
    ): IntRect {
        if (!kb.isValid()) return kb
        val navTop = systemWindows
            .filter { w ->
                w.isValid() && w.top > kb.top && w.top < kb.bottom && w.bottom >= kb.bottom - 2 &&
                    min(w.right, kb.right) - maxOf(w.left, kb.left) >= kb.width / 2
            }
            .minOfOrNull { it.top }
        val bottom = when {
            navTop != null -> navTop
            imeNavStripPx > 0 && screenBottom > 0 && kb.bottom >= screenBottom - 2 -> kb.bottom - imeNavStripPx
            else -> return kb
        }
        return if (bottom - kb.top >= 160) kb.copy(bottom = bottom) else kb
    }

    fun resolveKeyAreaBounds(
        kbBounds: IntRect,
        nodes: List<KeyNodeInfo>,
        family: KeyboardFamily
    ): IntRect {
        if (!kbBounds.isValid()) return kbBounds

        val bodyNode = nodes.firstOrNull { node ->
            val id = node.viewId.lowercase()
            node.bounds.isValid() &&
                KEY_BODY_MARKERS.any { id.contains(it) } &&
                node.bounds.height >= (kbBounds.height * 0.55f).toInt() &&
                node.bounds.width >= (kbBounds.width * 0.85f).toInt() &&
                node.bounds.top >= kbBounds.top &&
                node.bounds.bottom <= kbBounds.bottom + 4
        }
        if (bodyNode != null) {
            return bodyNode.bounds
        }

        val headerNode = nodes.firstOrNull { node ->
            val id = node.viewId.lowercase()
            node.bounds.isValid() &&
                HEADER_STRIP_MARKERS.any { id.contains(it) } &&
                node.bounds.top <= kbBounds.top + (kbBounds.height * 0.08f).toInt() &&
                node.bounds.height >= (kbBounds.height * 0.07f).toInt() &&
                node.bounds.height <= (kbBounds.height * 0.28f).toInt()
        }
        val bottomInset = (kbBounds.height * 0.015f).toInt()
        if (headerNode != null && headerNode.bounds.bottom < kbBounds.bottom - bottomInset) {
            return IntRect(
                left = kbBounds.left,
                top = headerNode.bounds.bottom,
                right = kbBounds.right,
                bottom = kbBounds.bottom - bottomInset
            )
        }

        val topRatio = when (family) {
            KeyboardFamily.GBOARD -> 0.145f
            KeyboardFamily.SAMSUNG -> 0.155f
            KeyboardFamily.SWIFTKEY -> 0.14f
            KeyboardFamily.AOSP -> 0.13f
            KeyboardFamily.GENERIC -> 0.145f
        }
        val fallbackTop = kbBounds.top + (kbBounds.height * topRatio).toInt()
        val fallbackBottom = kbBounds.bottom - bottomInset
        return if (fallbackBottom > fallbackTop) {
            IntRect(kbBounds.left, fallbackTop, kbBounds.right, fallbackBottom)
        } else {
            kbBounds
        }
    }

    fun extractLetterNodeMap(nodes: List<KeyNodeInfo>, kbBounds: IntRect): Map<String, IntRect> {
        if (!kbBounds.isValid()) return emptyMap()
        val maxW = (kbBounds.width * 0.70f).toInt()
        val maxH = (kbBounds.height * 0.35f).toInt()
        val result = linkedMapOf<String, IntRect>()

        for (node in nodes) {
            val b = node.bounds
            if (!b.isValid()) continue
            if (b.left < kbBounds.left - 4 || b.right > kbBounds.right + 4) continue
            if (b.top < kbBounds.top - 4 || b.bottom > kbBounds.bottom + 4) continue
            if (b.width !in 20..maxW || b.height !in 20..maxH) continue

            val key = normalizeKeyLabel(node.text) ?: normalizeKeyLabel(node.contentDesc) ?: continue
            result.putIfAbsent(key, b)
        }
        return result
    }

    fun isReliableNodeMap(map: Map<String, IntRect>): Boolean {
        var letterCount = 0
        for (c in 'a'..'z') {
            if (map.containsKey(c.toString())) letterCount++
        }
        return letterCount >= 15
    }

    fun observedGboardDigitLayer(keys: Map<String, IntRect>): KeyboardLayer? {
        val digits = ('0'..'9').count { keys.containsKey(it.toString()) }
        if (digits < 8) return null
        if (isReliableNodeMap(keys)) return KeyboardLayer.ALPHA
        return if (keys.containsKey("alpha") && ('a'..'z').none { keys.containsKey(it.toString()) }) {
            KeyboardLayer.SYMBOLS_1
        } else null
    }

    /** Mesmo campo de digitação: mesmo app e mesmo id (sem id, só o app não basta). */
    fun sameTypingField(origPkg: String?, origId: String?, pkg: String?, id: String?): Boolean =
        origPkg != null && origPkg == pkg && (origId == null && id == null || origId != null && origId == id)

    /** Correção de maiúscula/minúscula: toca Shift só nas correções de número par (0, 2, ...). */
    fun tapShiftOnCaseFix(previousFixes: Int): Boolean = previousFixes % 2 == 0

    /** Como digitar um dígito no Gboard a partir do que o teclado aberto mostra agora (Item 78). */
    enum class GboardDigitStrategy { NODE, NUMBER_ROW_GEOMETRY, TOGGLE_SYMBOLS, LEGACY }

    fun gboardDigitStrategy(keys: Map<String, IntRect>, digit: Char, hasNumberRow: Boolean): GboardDigitStrategy {
        if (observedGboardDigitLayer(keys) != null && keys.containsKey(digit.toString())) return GboardDigitStrategy.NODE
        val announced = isReliableNodeMap(keys) || keys.containsKey("alpha")
        if (announced && (keys.containsKey("symbols") || keys.containsKey("symbols_more"))) return GboardDigitStrategy.TOGGLE_SYMBOLS
        // Sem nós de tecla: com a linha de números os dígitos ficam na camada de letras e não
        // dependem de trocar de camada (o Gboard volta sozinho para "prime" no meio do número).
        if (hasNumberRow) return GboardDigitStrategy.NUMBER_ROW_GEOMETRY
        return GboardDigitStrategy.LEGACY
    }

    private fun normalizeKeyLabel(raw: String): String? {
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) return null
        val lower = trimmed.lowercase()
        if (trimmed.length == 1) {
            val c = lower[0]
            if (c in 'a'..'z' || c in '0'..'9' || c == 'ç' || c == ',' || c == '.') {
                return c.toString()
            }
        }
        return when {
            lower == "shift" || lower.contains("maiúscul") || lower.contains("maiuscul") || lower.contains("caps") -> "shift"
            lower == "delete" || lower == "backspace" || lower.contains("apagar") || lower.contains("excluir") -> "backspace"
            lower == "space" || lower == "espaço" || lower == "espaco" || lower.contains("barra de espaço") -> "space"
            lower == "!#1" || lower == "=\\<" || lower.contains("mais símbolos") || lower.contains("more symbols") -> "symbols_more"
            lower == "?123" || lower == "123" || lower.contains("símbolos") || lower.contains("simbolos") || lower.contains("symbols") -> "symbols"
            lower == "abc" || lower.contains("letras") || lower.contains("letters") -> "alpha"
            lower == "enter" || lower == "enviar" || lower == "pesquisar" || lower == "ir" || lower == "concluído" || lower == "search" -> "enter"
            lower == "vírgula" || lower == "virgula" -> ","
            lower == "ponto" -> "."
            else -> null
        }
    }

    fun requiredLayerFor(ch: Char, cal: KeyboardCalibration): KeyboardLayer? {
        val lower = ch.lowercaseChar()
        return when {
            lower in 'a'..'z' -> KeyboardLayer.ALPHA
            lower == ' ' || lower == ',' || lower == '.' -> KeyboardLayer.ALPHA
            lower == 'ç' && cal.hasCedillaKey -> KeyboardLayer.ALPHA
            ch in '0'..'9' -> if (cal.hasNumberRow) KeyboardLayer.ALPHA else KeyboardLayer.SYMBOLS_1
            ROW_SYM1_GBOARD.contains(ch) || ROW_SYM1_ALT.contains(ch) || ROW_SYM1_ROW2.contains(ch) -> KeyboardLayer.SYMBOLS_1
            ROW_SYM2_ROW0.contains(ch) || ROW_SYM2_ROW1.contains(ch) || ROW_SYM2_ROW2.contains(ch) -> KeyboardLayer.SYMBOLS_2
            else -> null
        }
    }

    fun computeCharKeyRect(ch: Char, layer: KeyboardLayer, cal: KeyboardCalibration): IntRect? {
        if (!cal.keyAreaBounds.isValid()) return null
        val totalRows = if (cal.hasNumberRow) 5 else 4
        val alphaOffset = if (cal.hasNumberRow) 1 else 0

        if (cal.hasNumberRow && ch in '0'..'9') {
            val col = if (ch == '0') 9 else ch - '1'
            return grid10(cal.keyAreaBounds, totalRows, 0, col)
        }

        return when (layer) {
            KeyboardLayer.ALPHA -> computeAlphaCharRect(ch.lowercaseChar(), cal, totalRows, alphaOffset)
            KeyboardLayer.SYMBOLS_1 -> computeSym1CharRect(ch, cal, totalRows, alphaOffset)
            KeyboardLayer.SYMBOLS_2 -> computeSym2CharRect(ch, cal, totalRows, alphaOffset)
        }
    }

    private fun computeAlphaCharRect(
        ch: Char,
        cal: KeyboardCalibration,
        totalRows: Int,
        alphaOffset: Int
    ): IntRect? {
        val area = cal.keyAreaBounds
        ROW_QWERTY.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid10(area, totalRows, alphaOffset, col)
        }
        if (cal.hasCedillaKey) {
            ROW_ASDF_10_CEDILLA.indexOf(ch).takeIf { it >= 0 }?.let { col ->
                return grid10(area, totalRows, alphaOffset + 1, col)
            }
        } else {
            ROW_ASDF_9.indexOf(ch).takeIf { it >= 0 }?.let { col ->
                return grid9Centered(area, totalRows, alphaOffset + 1, col)
            }
        }
        ROW_ZXCV.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid7Middle(area, totalRows, alphaOffset + 2, col)
        }
        return when (ch) {
            ' ' -> cellRect(area, totalRows, alphaOffset + 3, 0.30f, 0.72f)
            ',' -> cellRect(area, totalRows, alphaOffset + 3, 0.17f, 0.27f)
            '.' -> cellRect(area, totalRows, alphaOffset + 3, 0.75f, 0.85f)
            else -> null
        }
    }

    private fun computeSym1CharRect(
        ch: Char,
        cal: KeyboardCalibration,
        totalRows: Int,
        alphaOffset: Int
    ): IntRect? {
        val area = cal.keyAreaBounds
        ROW_DIGITS.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid10(area, totalRows, alphaOffset, col)
        }
        val symRow1 = if (cal.symbolLayoutVariant == 1) ROW_SYM1_ALT else ROW_SYM1_GBOARD
        symRow1.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid10(area, totalRows, alphaOffset + 1, col)
        }
        // Permite encontrar '%' mesmo no layout padrão ou '_' na variante alternativa.
        if (ch == '%' && cal.symbolLayoutVariant == 0) {
            return grid10(area, totalRows, alphaOffset + 1, 3)
        }
        ROW_SYM1_ROW2.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid7Middle(area, totalRows, alphaOffset + 2, col)
        }
        return when (ch) {
            ' ' -> cellRect(area, totalRows, alphaOffset + 3, 0.30f, 0.72f)
            ',' -> cellRect(area, totalRows, alphaOffset + 3, 0.17f, 0.27f)
            '.' -> cellRect(area, totalRows, alphaOffset + 3, 0.75f, 0.85f)
            else -> null
        }
    }

    private fun computeSym2CharRect(
        ch: Char,
        cal: KeyboardCalibration,
        totalRows: Int,
        alphaOffset: Int
    ): IntRect? {
        val area = cal.keyAreaBounds
        ROW_SYM2_ROW0.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid10(area, totalRows, alphaOffset, col)
        }
        ROW_SYM2_ROW1.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid10(area, totalRows, alphaOffset + 1, col)
        }
        ROW_SYM2_ROW2.indexOf(ch).takeIf { it >= 0 }?.let { col ->
            return grid7Middle(area, totalRows, alphaOffset + 2, col)
        }
        return when (ch) {
            ' ' -> cellRect(area, totalRows, alphaOffset + 3, 0.30f, 0.72f)
            ',' -> cellRect(area, totalRows, alphaOffset + 3, 0.17f, 0.27f)
            '.' -> cellRect(area, totalRows, alphaOffset + 3, 0.75f, 0.85f)
            else -> null
        }
    }

    fun computeSpecialKeyRect(key: SpecialKey, cal: KeyboardCalibration): IntRect {
        val area = cal.keyAreaBounds
        val totalRows = if (cal.hasNumberRow) 5 else 4
        val rowShift = totalRows - 2
        val rowSpace = totalRows - 1
        return when (key) {
            SpecialKey.SHIFT, SpecialKey.SYMBOLS_MORE -> cellRect(area, totalRows, rowShift, 0.00f, 0.14f)
            SpecialKey.BACKSPACE -> cellRect(area, totalRows, rowShift, 0.86f, 1.00f)
            SpecialKey.SYMBOLS_TOGGLE, SpecialKey.ALPHA_TOGGLE -> cellRect(area, totalRows, rowSpace, 0.00f, 0.14f)
            SpecialKey.COMMA -> cellRect(area, totalRows, rowSpace, 0.18f, 0.27f)
            SpecialKey.SPACE -> cellRect(area, totalRows, rowSpace, 0.32f, 0.70f)
            SpecialKey.PERIOD -> cellRect(area, totalRows, rowSpace, 0.75f, 0.85f)
            SpecialKey.ENTER -> cellRect(area, totalRows, rowSpace, 0.86f, 1.00f)
        }
    }

    fun jitteredTouchPoint(rect: IntRect, randomFloat: () -> Float): TouchPoint {
        val maxDx = min(6f, rect.width * 0.16f)
        val maxDy = min(5f, rect.height * 0.14f)
        val r1 = randomFloat().coerceIn(-1f, 1f)
        val r2 = randomFloat().coerceIn(-1f, 1f)

        val minX = (rect.left + 2).toFloat()
        val maxX = (rect.right - 2).toFloat().coerceAtLeast(minX)
        val minY = (rect.top + 2).toFloat()
        val maxY = (rect.bottom - 2).toFloat().coerceAtLeast(minY)

        val x = (rect.centerX + r1 * maxDx).coerceIn(minX, maxX)
        val y = (rect.centerY + r2 * maxDy).coerceIn(minY, maxY)
        return TouchPoint(x, y)
    }

    fun accentDragTarget(baseRect: IntRect, slotOffset: Int, kbBounds: IntRect): TouchPoint {
        val minX = kbBounds.left + 12f
        val maxX = (kbBounds.right - 12f).coerceAtLeast(minX)
        val minY = kbBounds.top + 8f
        val maxY = (kbBounds.bottom - 8f).coerceAtLeast(minY)

        val x = (baseRect.centerX + slotOffset * baseRect.width * 0.96f).coerceIn(minX, maxX)
        val y = (baseRect.centerY - baseRect.height * 0.90f).coerceIn(minY, maxY)
        return TouchPoint(x, y)
    }

    fun commonPrefixLength(a: String, b: String): Int {
        val limit = min(a.length, b.length)
        var i = 0
        while (i < limit && a[i] == b[i]) {
            i++
        }
        return i
    }

    private fun grid10(area: IntRect, totalRows: Int, row: Int, col: Int): IntRect =
        cellRect(area, totalRows, row, col * 0.10f, (col + 1) * 0.10f)

    private fun grid9Centered(area: IntRect, totalRows: Int, row: Int, col: Int): IntRect =
        cellRect(area, totalRows, row, (0.5f + col) * 0.10f, (1.5f + col) * 0.10f)

    private fun grid7Middle(area: IntRect, totalRows: Int, row: Int, col: Int): IntRect =
        cellRect(area, totalRows, row, 0.15f + col * 0.10f, 0.15f + (col + 1) * 0.10f)

    private fun cellRect(
        area: IntRect,
        totalRows: Int,
        row: Int,
        leftRatio: Float,
        rightRatio: Float
    ): IntRect {
        val w = area.width.toFloat()
        val rowH = area.height.toFloat() / totalRows
        return IntRect(
            left = area.left + (w * leftRatio).toInt(),
            top = area.top + (rowH * row).toInt(),
            right = area.left + (w * rightRatio).toInt(),
            bottom = area.top + (rowH * (row + 1)).toInt()
        )
    }
}
