package com.esfera.agent.typing

import android.content.Context
import android.icu.text.BreakIterator
import android.os.SystemClock
import android.text.InputType
import android.util.Log
import android.view.accessibility.AccessibilityNodeInfo
import com.esfera.agent.accessibility.EsferaAccessibilityService
import kotlin.math.max
import kotlin.random.Random
import org.json.JSONArray
import org.json.JSONObject

/**
 * Motor de digitação tecla a tecla por toques físicos reais (`dispatchGesture`) sobre o
 * teclado nativo aberto na tela, com calibração em cache e verificação em malha fechada.
 *
 * Apenas grafemas emoji são inseridos pontualmente no campo focado (sem teclado próprio).
 */
class NativeKeyboardTyper(
    private val service: EsferaAccessibilityService
) {
    companion object {
        private const val TAG = "EsferaTyping"
        private const val PREFS_NAME = "esfera_kb_cal"
        private const val FIELD_SETTLE_MS = 55L
        private const val LAYER_SWITCH_MS = 95L
        private const val SHIFT_SWITCH_MS = 70L
        private const val CHANGE_TIMEOUT_MS = 450L
        private const val CHANGE_POLL_MS = 20L
        private const val CHANGE_SETTLE_MS = 25L

        /** Caracteres invisíveis que alguns campos (busca do WhatsApp) mantêm no texto. */
        private const val INVISIBLE_CHARS = "\u200B\uFEFF\u2060"

        /** Pressão curta por obrigação: começa no mínimo que abre o popup e só sobe se não abrir. */
        private val HOLD_STEPS = listOf(300L, 380L, 480L, 620L)
        private const val ACCENT_DRAG_MS = 60L
        private const val PROBE_TIMEOUT_MS = 380L

        /** Acentos do português que o mapa completo aprende de antemão. */
        const val PT_ACCENTS = "áàâãéêíóôõúüç"
    }

    /**
     * Mapa aprendido do teclado (por IME + área do teclado): onde fica cada acento no popup da
     * pressão longa e em que camada/ponto fica cada símbolo. Aprende sob demanda e guarda em prefs.
     */
    private class LearnedMap(
        var holdMs: Long,
        /** acento (minúsculo) -> deslocamento (dx, dy) a partir do centro da tecla base */
        val accents: MutableMap<Char, Pair<Float, Float>> = mutableMapOf(),
        /** letra base -> índices de posição do popup já testados */
        val accentProbed: MutableMap<Char, MutableSet<Int>> = mutableMapOf(),
        /** símbolo -> (camada.ordinal, x, y) absolutos */
        val symbols: MutableMap<Char, Triple<Int, Float, Float>> = mutableMapOf(),
        /** "camada:fileira:coluna" já testado */
        val symbolProbed: MutableSet<String> = mutableSetOf(),
        /** alturas medidas das fileiras do popup de acentos, em fileiras de tecla (negativas = acima) */
        val rowDys: MutableList<Float> = mutableListOf()
    )

    /** Momento do último toque real: o intervalo humano conta a partir dele, e a conferência
     *  da tecla acontece dentro desse intervalo (menor latência sem acelerar o ritmo). */
    private var lastTapAt = 0L

    /** Dica que o app devolve como texto quando o campo está vazio (ver limpeza em typeHuman). */
    private var ghostText: String? = null
    private var originalTypingTarget: AccessibilityNodeInfo? = null
    private var graphemeCount = 0
    private var touchCount = 0
    private var correctionCount = 0
    private var fallbackCount = 0
    private var invalidationCount = 0
    private var typingIme = "desconhecido"

    private fun typingMetrics() = "ime=$typingIme grafemas=$graphemeCount toques=$touchCount " +
        "correcoes=$correctionCount fallbacks=$fallbackCount invalidacoes=$invalidationCount"

    private fun invalidateCalibration(key: String) {
        if (!prefs.contains(key)) return
        prefs.edit().remove(key).apply()
        invalidationCount++
        Log.w(TAG, "Calibracao do teclado invalidada ($typingIme)")
    }

    private var learned: LearnedMap? = null
    private var learnedKey: String? = null

    private val prefs by lazy {
        service.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    }

    fun typeHuman(id: String, text: String, delays: List<Long>, clear: Boolean) {
        val target = service.findTypingTarget()
        originalTypingTarget = target
        val failure = try {
            if (target == null) "sem campo editavel na tela"
            else typeHumanInner(id, text, delays, clear, target)
        } catch (t: Throwable) {
            "erro durante a digitacao (${t.javaClass.simpleName})"
        }
        if (failure != null) finishTypingFailure(id, target, failure)
    }

    private fun finishTypingFailure(id: String, target: AccessibilityNodeInfo?, reason: String) {
        val field = when {
            target == null -> "sem_campo"
            clearAfterFail(target) -> "vazio"
            else -> "limpeza_nao_confirmada"
        }
        Log.w(TAG, "TYPED $id FAIL via=teclado_nativo campo=$field ${typingMetrics()} $reason")
    }

    private fun clearAfterFail(original: AccessibilityNodeInfo): Boolean {
        // Trabalha no nó original; se o app o recriou, no campo atual do mesmo app e com o mesmo id.
        // Foco em outro campo ou aplicativo: não mexe.
        val target = if (original.refresh()) original else service.findTypingTarget()?.takeIf {
            KeyboardGeometry.sameTypingField(original.packageName?.toString(), original.viewIdResourceName,
                it.packageName?.toString(), it.viewIdResourceName)
        } ?: return false
        return try {
            repeat(2) {
                if (!target.refresh() || !target.isEditable) return false
                service.setNodeTextAndMoveCursorToEnd(target, "")
                Thread.sleep(150)
                if (target.refresh() && service.readNodeTextWithoutHint(target)
                        .all { it in INVISIBLE_CHARS }) return true
            }
            false
        } catch (_: Exception) {
            false
        }
    }

    private fun typeHumanInner(
        id: String,
        text: String,
        delays: List<Long>,
        clear: Boolean,
        first: AccessibilityNodeInfo
    ): String? {
        val targetId = first.viewIdResourceName
        val targetPackage = first.packageName?.toString() ?: ""
        val isSearchField = targetId?.contains("search", ignoreCase = true) == true
        val autoCapSupported = !isSearchField && (
            (first.inputType and (
                InputType.TYPE_TEXT_FLAG_CAP_SENTENCES or
                    InputType.TYPE_TEXT_FLAG_CAP_WORDS or
                    InputType.TYPE_TEXT_FLAG_CAP_CHARACTERS
                )) != 0
            )

        first.performAction(AccessibilityNodeInfo.ACTION_FOCUS)

        if (clear) {
            val existing = service.readNodeTextWithoutHint(first)
            if (existing.isNotEmpty()) {
                if (!service.setNodeTextAndMoveCursorToEnd(first, "")) {
                    return "campo recusou a limpeza inicial"
                }
                Thread.sleep(150)
                // Campo limpo por acessibilidade: o WhatsApp passa a devolver a dica ("Mensagem")
                // como texto, sem marcar isShowingHintText. Guarda esse fantasma para tratar como vazio,
                // senão a conferência final grava a dica junto com a mensagem (visto em 19/11).
                val ghost = readFieldText(targetId)?.second.orEmpty()
                if (ghost.isNotEmpty()) {
                    ghostText = ghost
                    Log.i(TAG, "Campo limpo devolve dica como texto (tratada como vazio)")
                }
            }
        }

        val kbInitial = ensureKeyboardVisible(targetId)
        if (kbInitial == null) return "teclado nativo nao abriu"

        val imePkg = service.currentDefaultImePackage() ?: "desconhecido"
        typingIme = imePkg
        val (kbBounds, initialNodes) = kbInitial
        val nodeMap = KeyboardGeometry.extractLetterNodeMap(initialNodes, kbBounds)
        val calKey = buildCalibrationKey(imePkg, kbBounds)
        val cal = resolveCalibration(calKey, imePkg, kbBounds, initialNodes, nodeMap, targetId)
        loadMap(calKey)

        val initialFieldText = readFieldText(targetId)?.second ?: return "campo indisponivel apos calibracao"
        if (clear && initialFieldText.isNotEmpty()) return "campo nao ficou vazio apos a limpeza inicial"
        val expected = StringBuilder(initialFieldText)

        var currentLayer = KeyboardLayer.ALPHA
        var shiftExpected = initialFieldText.isEmpty() && autoCapSupported
        var consecutiveMisses = 0
        var emojiCount = 0

        val iterator = BreakIterator.getCharacterInstance().apply { setText(text) }
        var start = iterator.first()
        var end = iterator.next()
        var cpIndex = 0
        var lastKeyEndedAt = SystemClock.uptimeMillis()

        while (end != BreakIterator.DONE) {
            val grapheme = text.substring(start, end)
            val cpCount = grapheme.codePointCount(0, grapheme.length)
            var delayMs = 0L
            repeat(cpCount) {
                delayMs += (delays.getOrNull(cpIndex++) ?: 110L).coerceAtLeast(0L)
            }

            val elapsed = SystemClock.uptimeMillis() - (if (lastTapAt > 0L) lastTapAt else lastKeyEndedAt)
            val waitMs = max(15L, delayMs - elapsed)
            Thread.sleep(waitMs)

            val fieldCheck = readFieldText(targetId)
            if (fieldCheck == null) {
                return "campo de texto mudou na tecla ${graphemeCount + 1}"
            }
            val (targetNode, beforeActual) = fieldCheck
            graphemeCount++

            if (KeyboardGeometry.isEmojiGrapheme(grapheme)) {
                val desired = beforeActual + grapheme
                val inserted = service.setNodeTextAndMoveCursorToEnd(targetNode, desired) ||
                    service.pasteGraphemeFallback(targetNode, grapheme)
                if (!inserted) {
                    return "falha ao inserir emoji na tecla $graphemeCount"
                }
                expected.setLength(0)
                expected.append(desired)
                emojiCount++
                consecutiveMisses = 0
                ensureKeyboardVisible(targetId)
                lastKeyEndedAt = SystemClock.uptimeMillis()
                start = end
                end = iterator.next()
                continue
            }

            if (KeyboardGeometry.isLineBreakGrapheme(grapheme) && KeyboardGeometry.lineBreakViaField(targetPackage)) {
                // WhatsApp: linha nova real dentro da mesma bolha, sem tocar Enter (que pode ser
                // "Enviar"). Antes virava espaço e a carta chegava corrida (Item 25, 25/11/2026).
                val desired = expected.toString() + "\n"
                if (!insertPointFallback(targetId, desired) || !awaitFieldEquals(targetId, desired)) {
                    return "quebra de linha nao entrou no campo na tecla $graphemeCount"
                }
                expected.append('\n')
                shiftExpected = autoCapSupported
                ensureKeyboardVisible(targetId)
                lastKeyEndedAt = SystemClock.uptimeMillis()
                start = end
                end = iterator.next()
                continue
            }

            val normalizedChar: Char? = when {
                KeyboardGeometry.isLineBreakGrapheme(grapheme) -> '\n'
                grapheme.length == 1 -> grapheme[0]
                else -> null
            }

            if (normalizedChar == null) {
                val desired = expected.toString() + grapheme
                if (!insertPointFallback(targetId, desired)) {
                    return "falha ao inserir grafema complexo $graphemeCount"
                }
                expected.append(grapheme)
                fallbackCount++
                consecutiveMisses = 0
                lastKeyEndedAt = SystemClock.uptimeMillis()
                start = end
                end = iterator.next()
                continue
            }

            val ch = normalizedChar
            val graphemeStr = ch.toString()

            if (cal.family == KeyboardFamily.GBOARD && ch in '0'..'9') {
                when (val tap = typeVerifiedGboardDigit(targetId, ch, expected.toString(), cal) { touchCount++ }) {
                    is DigitTap.Typed -> {
                        currentLayer = tap.layer
                        expected.append(ch)
                        consecutiveMisses = 0
                        lastKeyEndedAt = SystemClock.uptimeMillis()
                        start = end
                        end = iterator.next()
                        continue
                    }
                    DigitTap.Failed -> {
                        // Dígito errado ou camada não confirmada: aborta sem enviar; o FAIL limpa o campo
                        // e o item volta para a fila (Itens 73 e 78).
                        invalidateCalibration(calKey)
                        return "camada numerica ou digito nao confirmado na tecla $graphemeCount"
                    }
                    DigitTap.Legacy -> Unit // sem nós e sem linha de números: caminho geométrico antigo
                }
            }

            if (ch == '\n') {
                val enterRect = resolveSpecialRect(SpecialKey.ENTER, cal, nodeMap)
                touchPointJittered(enterRect)
                touchCount++
                val afterEnter = awaitFieldChange(targetId, expected.toString())
                if (afterEnter != null && afterEnter.length > expected.length && afterEnter.startsWith(expected.toString())) {
                    expected.setLength(0)
                    expected.append(afterEnter)
                    shiftExpected = autoCapSupported
                } else {
                    val desired = expected.toString() + "\n"
                    insertPointFallback(targetId, desired)
                    expected.append('\n')
                    fallbackCount++
                }
                lastKeyEndedAt = SystemClock.uptimeMillis()
                start = end
                end = iterator.next()
                continue
            }

            val accentSpec = KeyboardGeometry.accentSpecFor(ch)
            if (accentSpec != null && !(ch.lowercaseChar() == 'ç' && cal.hasCedillaKey)) {
                val accentResult = typeAccentedChar(
                    targetId = targetId,
                    ch = ch,
                    spec = accentSpec,
                    cal = cal,
                    nodeMap = nodeMap,
                    expected = expected,
                    currentLayer = currentLayer,
                    shiftExpected = shiftExpected,
                    onLayerChanged = { currentLayer = it },
                    onShiftChanged = { shiftExpected = it },
                    onTouch = { touchCount++ },
                    onCorrection = { correctionCount++ }
                )
                if (accentResult.success) {
                    consecutiveMisses = 0
                } else {
                    val desired = expected.toString() + graphemeStr
                    if (!insertPointFallback(targetId, desired)) {
                        return "falha ao inserir acento na tecla $graphemeCount"
                    }
                    expected.append(ch)
                    fallbackCount++
                    shiftExpected = false
                }
                lastKeyEndedAt = SystemClock.uptimeMillis()
                start = end
                end = iterator.next()
                continue
            }

            val neededLayer = resolveSymbolLayer(
                ch = ch,
                targetId = targetId,
                before = expected.toString(),
                cal = cal,
                nodeMap = nodeMap,
                getLayer = { currentLayer },
                setLayer = { currentLayer = it },
                onTouch = { touchCount++ }
            ) ?: KeyboardGeometry.requiredLayerFor(ch, cal)
            if (neededLayer == null) {
                val desired = expected.toString() + graphemeStr
                if (!insertPointFallback(targetId, desired)) {
                    return "falha ao inserir simbolo na tecla $graphemeCount"
                }
                expected.append(ch)
                fallbackCount++
                shiftExpected = false
                lastKeyEndedAt = SystemClock.uptimeMillis()
                start = end
                end = iterator.next()
                continue
            }

            val normalOk = typeStandardChar(
                targetId = targetId,
                ch = ch,
                neededLayer = neededLayer,
                cal = cal,
                nodeMap = nodeMap,
                expected = expected,
                autoCapSupported = autoCapSupported,
                getLayer = { currentLayer },
                setLayer = { currentLayer = it },
                getShift = { shiftExpected },
                setShift = { shiftExpected = it },
                onTouch = { touchCount++ },
                onCorrection = { correctionCount++ }
            )

            if (normalOk) {
                consecutiveMisses = 0
            } else {
                consecutiveMisses++
                if (consecutiveMisses >= 3) {
                    invalidateCalibration(calKey)
                }
                val desired = expected.toString() + graphemeStr
                if (!insertPointFallback(targetId, desired)) {
                    return "falha no fallback da tecla $graphemeCount"
                }
                expected.append(ch)
                fallbackCount++
                if (ch.isLetter()) shiftExpected = false
            }

            lastKeyEndedAt = SystemClock.uptimeMillis()
            start = end
            end = iterator.next()
        }

        // Conferência final para garantir que nenhuma autocorreção residual alterou o texto.
        val finalRead = readFieldText(targetId) ?: return "campo indisponivel na conferencia final"
        val desired = expected.toString()
        if (finalRead.second != desired) {
            if (!service.setNodeTextAndMoveCursorToEnd(finalRead.first, desired) ||
                !awaitFieldEquals(targetId, desired)) return "texto divergiu na conferencia final"
            correctionCount++
        }

        Log.i(
            TAG,
            "TYPED $id OK via=teclado_nativo ${typingMetrics()} emojis=$emojiCount"
        )
        return null
    }

    private data class AccentAttemptResult(val success: Boolean)

    /**
     * Acento por pressão curta + arraste até a posição aprendida no popup do teclado nativo.
     * Sem posição aprendida, mapeia o popup da letra base na hora (testa e desfaz) e grava.
     */
    private fun typeAccentedChar(
        targetId: String?,
        ch: Char,
        spec: AccentSpec,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        expected: StringBuilder,
        currentLayer: KeyboardLayer,
        shiftExpected: Boolean,
        onLayerChanged: (KeyboardLayer) -> Unit,
        onShiftChanged: (Boolean) -> Unit,
        onTouch: () -> Unit,
        onCorrection: () -> Unit
    ): AccentAttemptResult {
        val map = learned ?: return AccentAttemptResult(false)
        if (currentLayer != KeyboardLayer.ALPHA) {
            switchLayer(currentLayer, KeyboardLayer.ALPHA, cal, nodeMap, onTouch)
            onLayerChanged(KeyboardLayer.ALPHA)
        }

        val baseRect = resolveCharRect(spec.baseChar, KeyboardLayer.ALPHA, cal, nodeMap)
            ?: return AccentAttemptResult(false)
        val cx = baseRect.centerX.toFloat()
        val cy = baseRect.centerY.toFloat()
        val lower = ch.lowercaseChar()

        val offset = map.accents[lower]
            ?: learnAccent(lower, spec.baseChar, cx, cy, cal, nodeMap, targetId, expected.toString(), map, onTouch)
            ?: return AccentAttemptResult(false)

        if (spec.upper != shiftExpected) {
            tapSpecialKey(SpecialKey.SHIFT, cal, nodeMap, onTouch)
            Thread.sleep(SHIFT_SWITCH_MS)
            onShiftChanged(spec.upper)
        }

        val before = expected.toString()
        val wanted = before + ch
        for (attempt in 0..2) {
            lastTapAt = SystemClock.uptimeMillis()
            service.longPressAndDragBlocking(cx, cy, map.holdMs, cx + offset.first, cy + offset.second, ACCENT_DRAG_MS)
            onTouch()
            val actual = awaitFieldChange(targetId, before) ?: return AccentAttemptResult(false)
            if (actual == wanted) {
                expected.append(ch)
                onShiftChanged(false)
                return AccentAttemptResult(true)
            }
            val oneMore = actual.length == before.length + 1 && actual.startsWith(before)
            val produced = if (oneMore) actual.last() else null
            if (actual != before) {
                restoreField(targetId, before, cal, nodeMap, onTouch)
                onCorrection()
            }
            when {
                // Só a caixa saiu errada: inverte o Shift e repete o mesmo gesto.
                produced != null && produced.equals(ch, ignoreCase = true) -> {
                    tapSpecialKey(SpecialKey.SHIFT, cal, nodeMap, onTouch)
                    Thread.sleep(SHIFT_SWITCH_MS)
                    onShiftChanged(ch.isUpperCase())
                }
                // Popup não abriu (saiu a letra base, nada ou deslize): pressão curta demais, sobe um degrau.
                produced == null || produced.equals(spec.baseChar, ignoreCase = true) -> {
                    val next = HOLD_STEPS.firstOrNull { it > map.holdMs } ?: return AccentAttemptResult(false)
                    map.holdMs = next
                    saveMap()
                }
                // Abriu mas caiu em outro caractere: o mapa desta letra ficou velho, reaprende na próxima.
                else -> {
                    map.accents.remove(lower)
                    map.accentProbed.remove(spec.baseChar)
                    saveMap()
                    return AccentAttemptResult(false)
                }
            }
        }
        return AccentAttemptResult(false)
    }

    /** Posições candidatas do popup de acentos: duas fileiras acima da tecla, colunas para os dois lados. */
    private fun accentCandidateOffsets(cal: KeyboardCalibration, rowDys: List<Float> = emptyList()): List<Pair<Float, Float>> {
        val pitch = cal.keyAreaBounds.width / 10f
        val rowH = cal.keyAreaBounds.height.toFloat() / (if (cal.hasNumberRow) 5 else 4)
        // Medido em 2 aparelhos (Moto G22 720x1600 e Multilaser F Pro 2 480x960): o popup do Gboard
        // tem fileiras ~1,2–1,4 e ~1,95–2,3 fileiras acima da tecla, células de 1,01–1,07 tecla.
        val cellW = pitch * 1.04f
        // A altura das fileiras do popup muda de aparelho para aparelho: usa a medida (learnPopupRows).
        val rows = (if (rowDys.isNotEmpty()) rowDys else listOf(-1.25f, -2.05f)).map { it * rowH }
        val cols = listOf(0, 1, -1, 2, -2, 3, -3, 4, -4, 5, -5)
        return rows.flatMap { dy -> cols.map { c -> (c * cellW) to dy } }
    }

    /**
     * Mapeia o popup da letra [base] até achar [target]: cada teste é pressão curta + arraste,
     * lê o que entrou, grava a posição de tudo o que aparecer e desfaz. Devolve o deslocamento do alvo.
     * Com [target] nulo, mapeia o popup inteiro.
     */
    private fun learnAccent(
        target: Char?,
        base: Char,
        cx: Float,
        cy: Float,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        targetId: String?,
        before: String,
        map: LearnedMap,
        onTouch: () -> Unit
    ): Pair<Float, Float>? {
        if (map.rowDys.isEmpty()) {
            learnPopupRows(base, cx, cy, cal, nodeMap, targetId, before, map, onTouch)
            map.accentProbed.clear()
        }
        val cands = accentCandidateOffsets(cal, map.rowDys)
        val probed = map.accentProbed.getOrPut(base) { mutableSetOf() }
        val minX = cal.keyboardBounds.left + 6f
        val maxX = cal.keyboardBounds.right - 6f
        var hold = map.holdMs
        var raises = 0
        var i = 0
        while (i < cands.size) {
            val off = cands[i]
            if (i in probed) { i++; continue }
            val x = cx + off.first
            if (x < minX || x > maxX) {
                probed.add(i); i++; continue
            }
            service.longPressAndDragBlocking(cx, cy, hold, x, cy + off.second, ACCENT_DRAG_MS)
            onTouch()
            val after = awaitFieldChange(targetId, before, PROBE_TIMEOUT_MS)
            if (after == null) {
                saveMap()
                return null
            }
            if (after != before) restoreField(targetId, before, cal, nodeMap, onTouch)
            val delta = if (after.startsWith(before)) after.substring(before.length) else after
            Log.d(TAG, "sonda acento base=$base idx=$i pressao=$hold saiu='$delta'")
            // Saiu palavra de deslize ou a própria letra: o popup não abriu, a pressão foi curta
            // demais para este aparelho. Sobe um degrau e repete a MESMA posição.
            val popupNotOpened = delta.length > 1 || (delta.length == 1 && delta[0].lowercaseChar() in 'a'..'z')
            // Só a coluna da própria tecla prova que o popup não abriu; fora dela, letra comum é
            // arraste para além do popup e não deve subir a pressão.
            if (popupNotOpened && off.first == 0f) {
                val next = HOLD_STEPS.firstOrNull { it > hold }
                if (next != null && raises < HOLD_STEPS.size) {
                    hold = next
                    raises++
                    map.holdMs = hold
                    continue
                }
                probed.add(i); i++; continue
            }
            probed.add(i)
            i++
            // Nada entrou: popup abriu mas a posição está fora dele.
            if (delta.isEmpty()) continue
            val c = delta[0].lowercaseChar()
            // Letra comum aqui é deslize residual, não acento: não grava.
            if (c in 'a'..'z') continue
            if (!map.accents.containsKey(c)) map.accents[c] = off
            if (c == target) {
                map.holdMs = hold
                saveMap()
                Log.i(TAG, "Mapa: '$target' em dx=${off.first.toInt()} dy=${off.second.toInt()} pressao=${hold}ms")
                return off
            }
        }
        map.holdMs = hold
        saveMap()
        return null
    }

    /**
     * Mede, uma vez por aparelho, a que altura ficam as fileiras do popup de acentos: sobe uma escada
     * de alturas na coluna da própria tecla e guarda o meio de cada faixa que produziu o mesmo caractere.
     */
    private fun learnPopupRows(
        base: Char,
        cx: Float,
        cy: Float,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        targetId: String?,
        before: String,
        map: LearnedMap,
        onTouch: () -> Unit
    ) {
        val rowH = cal.keyAreaBounds.height.toFloat() / (if (cal.hasNumberRow) 5 else 4)
        val ladder = listOf(-0.85f, -1.05f, -1.25f, -1.45f, -1.65f, -1.85f, -2.05f, -2.25f, -2.45f)
        val seen = mutableListOf<Pair<Float, Char?>>()
        var hold = map.holdMs
        var i = 0
        var raises = 0
        while (i < ladder.size) {
            val dy = ladder[i]
            service.longPressAndDragBlocking(cx, cy, hold, cx, cy + dy * rowH, ACCENT_DRAG_MS)
            onTouch()
            val after = awaitFieldChange(targetId, before, PROBE_TIMEOUT_MS) ?: return
            if (after != before) restoreField(targetId, before, cal, nodeMap, onTouch)
            val delta = if (after.startsWith(before)) after.substring(before.length) else after
            Log.d(TAG, "sonda fileira base=$base dy=$dy pressao=$hold saiu='$delta'")
            val notOpened = delta.length > 1 || (delta.length == 1 && delta[0].lowercaseChar() in 'a'..'z')
            if (notOpened && raises < HOLD_STEPS.size) {
                val next = HOLD_STEPS.firstOrNull { it > hold }
                if (next != null) { hold = next; raises++; map.holdMs = hold; continue }
            }
            seen.add(dy to (if (delta.length == 1 && !notOpened) delta[0] else null))
            i++
        }
        // Faixas seguidas com o mesmo caractere = uma fileira do popup; o meio da faixa é o alvo.
        val runs = mutableListOf<MutableList<Float>>()
        var lastChar: Char? = null
        for ((dy, c) in seen) {
            if (c == null) { lastChar = null; continue }
            if (c == lastChar && runs.isNotEmpty()) runs.last().add(dy) else runs.add(mutableListOf(dy))
            lastChar = c
        }
        val mids = runs.take(2).map { it.average().toFloat() }
        map.rowDys.clear()
        map.rowDys.addAll(if (mids.size == 2) mids else if (mids.size == 1) listOf(mids[0], mids[0] - 0.75f) else listOf(-1.25f, -2.05f))
        map.holdMs = hold
        saveMap()
        Log.i(TAG, "Fileiras do popup medidas: ${map.rowDys} (pressao=${hold}ms)")
    }

    /**
     * Pressão curta por obrigação: com o mapa pronto, tenta pressões menores num acento já mapeado
     * e fica com a menor que acerta duas vezes seguidas.
     */
    private fun trimHold(
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        targetId: String?,
        before: String,
        map: LearnedMap,
        onTouch: () -> Unit
    ) {
        val probe = listOf('á', 'é', 'ó', 'ã', 'ê').firstOrNull { map.accents.containsKey(it) } ?: return
        val base = KeyboardGeometry.accentSpecFor(probe)?.baseChar ?: return
        val rect = resolveCharRect(base, KeyboardLayer.ALPHA, cal, nodeMap) ?: return
        val off = map.accents[probe] ?: return
        val cx = rect.centerX.toFloat()
        val cy = rect.centerY.toFloat()
        for (hold in HOLD_STEPS.filter { it < map.holdMs }) {
            var hits = 0
            repeat(2) {
                service.longPressAndDragBlocking(cx, cy, hold, cx + off.first, cy + off.second, ACCENT_DRAG_MS)
                onTouch()
                val after = awaitFieldChange(targetId, before, PROBE_TIMEOUT_MS) ?: return
                if (after != before) restoreField(targetId, before, cal, nodeMap, onTouch)
                val delta = if (after.startsWith(before)) after.substring(before.length) else after
                if (delta.length == 1 && delta[0].lowercaseChar() == probe) hits++
            }
            Log.d(TAG, "ajuste de pressao ${hold}ms: $hits/2")
            if (hits == 2) {
                map.holdMs = hold
                saveMap()
                return
            }
        }
    }

    /** Volta o campo exatamente para [before]: um Backspace real quando sobrou 1 caractere, senão restauração direta. */
    private fun restoreField(
        targetId: String?,
        before: String,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        onTouch: () -> Unit
    ) {
        val now = readFieldText(targetId)?.second ?: return
        if (now == before) return
        if (now.length == before.length + 1 && now.startsWith(before)) {
            tapSpecialKey(SpecialKey.BACKSPACE, cal, nodeMap, onTouch)
            if (awaitFieldEquals(targetId, before)) return
        }
        insertPointFallback(targetId, before)
        awaitFieldEquals(targetId, before)
    }

    private fun isLearnableSymbol(ch: Char): Boolean =
        !ch.isLetterOrDigit() && !ch.isWhitespace() && ch != ',' && ch != '.' && !ch.isSurrogate()

    /**
     * Camada do símbolo pelo mapa aprendido; se ainda não mapeado, varre as telas de símbolos
     * (?123 e =\<) tocando cada tecla, grava o que sair e desfaz, até achar [ch].
     */
    private fun resolveSymbolLayer(
        ch: Char,
        targetId: String?,
        before: String,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        getLayer: () -> KeyboardLayer,
        setLayer: (KeyboardLayer) -> Unit,
        onTouch: () -> Unit
    ): KeyboardLayer? {
        val map = learned ?: return null
        map.symbols[ch]?.let { return KeyboardLayer.values()[it.first] }
        if (!isLearnableSymbol(ch)) return null
        return learnSymbols(ch, targetId, before, cal, nodeMap, getLayer, setLayer, onTouch)
    }

    /** Centros das teclas de caractere de uma tela de símbolos (fileiras de 10, 10 e 7). */
    private fun symbolCells(cal: KeyboardCalibration): List<Triple<String, Float, Float>> {
        val area = cal.keyAreaBounds
        val totalRows = if (cal.hasNumberRow) 5 else 4
        val off = if (cal.hasNumberRow) 1 else 0
        val rowH = area.height.toFloat() / totalRows
        val w = area.width.toFloat()
        val out = mutableListOf<Triple<String, Float, Float>>()
        for (r in 0..2) {
            val y = area.top + rowH * (off + r + 0.5f)
            val cols = if (r < 2) 10 else 7
            for (c in 0 until cols) {
                val x = if (r < 2) area.left + w * (c + 0.5f) * 0.10f
                else area.left + w * (0.15f + (c + 0.5f) * 0.10f)
                out.add(Triple("$r:$c", x, y))
            }
        }
        return out
    }

    /** Varre as telas de símbolos atrás de [target] (ou todas, com [target] nulo). Devolve a camada achada. */
    private fun learnSymbols(
        target: Char?,
        targetId: String?,
        before: String,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        getLayer: () -> KeyboardLayer,
        setLayer: (KeyboardLayer) -> Unit,
        onTouch: () -> Unit
    ): KeyboardLayer? {
        val map = learned ?: return null
        val cells = symbolCells(cal)
        for (layer in listOf(KeyboardLayer.SYMBOLS_1, KeyboardLayer.SYMBOLS_2)) {
            for ((cellId, x, y) in cells) {
                val probeId = "${layer.ordinal}:$cellId"
                if (probeId in map.symbolProbed) continue
                var resynced = false
                for (tries in 0..1) {
                    if (getLayer() != layer) {
                        switchLayer(getLayer(), layer, cal, nodeMap, onTouch)
                        setLayer(layer)
                    }
                    service.clickBlocking(x, y, Random.nextLong(30L, 51L))
                    onTouch()
                    val after = awaitFieldChange(targetId, before, PROBE_TIMEOUT_MS) ?: run {
                        saveMap()
                        return null
                    }
                    if (after != before) restoreField(targetId, before, cal, nodeMap, onTouch)
                    val produced = if (after.length == before.length + 1 && after.startsWith(before)) after.last() else null
                    Log.d(TAG, "sonda simbolo $probeId antes='$before' depois='$after'")
                    if (produced != null && produced.lowercaseChar() in 'a'..'z' && !resynced) {
                        // O teclado voltou sozinho para letras: ressincroniza e testa esta tecla de novo.
                        setLayer(KeyboardLayer.ALPHA)
                        resynced = true
                        continue
                    }
                    map.symbolProbed.add(probeId)
                    if (produced != null && !produced.isLetter() && !map.symbols.containsKey(produced)) {
                        map.symbols[produced] = Triple(layer.ordinal, x, y)
                    }
                    if (target != null && produced == target) {
                        saveMap()
                        Log.i(TAG, "Mapa: '$target' na camada $layer x=${x.toInt()} y=${y.toInt()}")
                        return layer
                    }
                    break
                }
            }
        }
        saveMap()
        return null
    }

    private fun pointRect(x: Float, y: Float, cal: KeyboardCalibration): IntRect {
        val hw = (cal.keyAreaBounds.width / 40).coerceAtLeast(6)
        val hh = (cal.keyAreaBounds.height / 24).coerceAtLeast(6)
        return IntRect(x.toInt() - hw, y.toInt() - hh, x.toInt() + hw, y.toInt() + hh)
    }

    private fun loadMap(calKey: String): LearnedMap {
        if (learnedKey == calKey) learned?.let { return it }
        val m = parseMap(prefs.getString("map2_$calKey", null)) ?: LearnedMap(HOLD_STEPS.first())
        learned = m
        learnedKey = calKey
        return m
    }

    private fun saveMap() {
        val k = learnedKey ?: return
        val m = learned ?: return
        prefs.edit().putString("map2_$k", mapToJson(m)).apply()
    }

    private fun mapToJson(m: LearnedMap): String {
        val o = JSONObject()
        o.put("hold", m.holdMs)
        val acc = JSONObject()
        m.accents.forEach { (c, p) -> acc.put(c.toString(), JSONArray().put(p.first.toDouble()).put(p.second.toDouble())) }
        o.put("acc", acc)
        val ap = JSONObject()
        m.accentProbed.forEach { (b, s) -> ap.put(b.toString(), JSONArray(s.toList())) }
        o.put("accProbed", ap)
        val sym = JSONObject()
        m.symbols.forEach { (c, t) -> sym.put(c.toString(), JSONArray().put(t.first).put(t.second.toDouble()).put(t.third.toDouble())) }
        o.put("sym", sym)
        o.put("symProbed", JSONArray(m.symbolProbed.toList()))
        o.put("rows", JSONArray(m.rowDys.map { it.toDouble() }))
        return o.toString()
    }

    private fun parseMap(raw: String?): LearnedMap? {
        if (raw.isNullOrBlank()) return null
        return try {
            val o = JSONObject(raw)
            val m = LearnedMap(o.optLong("hold", HOLD_STEPS.first()))
            o.optJSONObject("acc")?.let { acc ->
                acc.keys().forEach { k ->
                    val a = acc.getJSONArray(k)
                    if (k.length == 1) m.accents[k[0]] = a.getDouble(0).toFloat() to a.getDouble(1).toFloat()
                }
            }
            o.optJSONObject("accProbed")?.let { ap ->
                ap.keys().forEach { k ->
                    val a = ap.getJSONArray(k)
                    if (k.length == 1) m.accentProbed[k[0]] = (0 until a.length()).map { a.getInt(it) }.toMutableSet()
                }
            }
            o.optJSONObject("sym")?.let { s ->
                s.keys().forEach { k ->
                    val a = s.getJSONArray(k)
                    if (k.length == 1) m.symbols[k[0]] = Triple(a.getInt(0), a.getDouble(1).toFloat(), a.getDouble(2).toFloat())
                }
            }
            o.optJSONArray("symProbed")?.let { a -> for (i in 0 until a.length()) m.symbolProbed.add(a.getString(i)) }
            o.optJSONArray("rows")?.let { a -> for (i in 0 until a.length()) m.rowDys.add(a.getDouble(i).toFloat()) }
            m
        } catch (_: Exception) {
            null
        }
    }

    /**
     * Mapeia o teclado inteiro de uma vez no campo focado (acentos do português + telas de símbolos),
     * deixando o campo como estava. Log: "MAPA <id> OK ...".
     */
    fun mapKeyboard(id: String, reset: Boolean = false) {
        val first = service.findTypingTarget() ?: run {
            Log.w(TAG, "MAPA $id FAIL sem campo editavel na tela")
            return
        }
        val targetId = first.viewIdResourceName
        first.performAction(AccessibilityNodeInfo.ACTION_FOCUS)
        val kb = ensureKeyboardVisible(targetId) ?: run {
            Log.w(TAG, "MAPA $id FAIL teclado nativo nao abriu")
            return
        }
        val imePkg = service.currentDefaultImePackage() ?: "desconhecido"
        val (kbBounds, nodes) = kb
        val nodeMap = KeyboardGeometry.extractLetterNodeMap(nodes, kbBounds)
        val calKey = buildCalibrationKey(imePkg, kbBounds)
        if (reset) prefs.edit().remove(calKey).remove("map2_$calKey").apply()
        val cal = resolveCalibration(calKey, imePkg, kbBounds, nodes, nodeMap, targetId)
        val map = loadMap(calKey)
        val before = readFieldText(targetId)?.second ?: ""
        var layer = KeyboardLayer.ALPHA
        var touches = 0
        val started = SystemClock.uptimeMillis()

        for (base in PT_ACCENTS.mapNotNull { KeyboardGeometry.accentSpecFor(it)?.baseChar }.distinct()) {
            val rect = resolveCharRect(base, KeyboardLayer.ALPHA, cal, nodeMap) ?: continue
            if (PT_ACCENTS.filter { KeyboardGeometry.accentSpecFor(it)?.baseChar == base }.all { map.accents.containsKey(it) }) continue
            learnAccent(null, base, rect.centerX.toFloat(), rect.centerY.toFloat(), cal, nodeMap, targetId, before, map) { touches++ }
        }
        trimHold(cal, nodeMap, targetId, before, map) { touches++ }
        learnSymbols(null, targetId, before, cal, nodeMap, { layer }, { layer = it }) { touches++ }
        if (layer != KeyboardLayer.ALPHA) switchLayer(layer, KeyboardLayer.ALPHA, cal, nodeMap) { touches++ }
        if (readFieldText(targetId)?.second != before) insertPointFallback(targetId, before)

        if (cal.family == KeyboardFamily.GBOARD) {
            var probe = before
            val digitsVerified = first.packageName?.toString() == service.packageName &&
                ('0'..'9').all { digit ->
                    when (typeVerifiedGboardDigit(targetId, digit, probe, cal) { touches++ }) {
                        is DigitTap.Typed -> { probe += digit; true }
                        DigitTap.Legacy -> true // nada a conferir sem nós nem linha de números
                        DigitTap.Failed -> false
                    }
                }
            val restored = readFieldText(targetId)?.second == before ||
                (insertPointFallback(targetId, before) && awaitFieldEquals(targetId, before))
            if (!digitsVerified || !restored) {
                invalidateCalibration(calKey)
                Log.w(TAG, "MAPA $id FAIL ime=$imePkg toques=$touches invalidacoes=$invalidationCount conferencia numerica falhou")
                return
            }
        }
        val missing = PT_ACCENTS.filter { !map.accents.containsKey(it) }
        Log.i(
            TAG,
            "MAPA $id OK ime=$imePkg digitos=${cal.family == KeyboardFamily.GBOARD} pressao=${map.holdMs}ms acentos=${map.accents.size} simbolos=${map.symbols.size} " +
                "faltam='$missing' toques=$touches tempo=${SystemClock.uptimeMillis() - started}ms"
        )
    }

    private sealed interface DigitTap {
        data class Typed(val layer: KeyboardLayer) : DigitTap
        object Failed : DigitTap
        object Legacy : DigitTap
    }

    private fun typeVerifiedGboardDigit(
        targetId: String?, digit: Char, before: String, cal: KeyboardCalibration, onTouch: () -> Unit
    ): DigitTap {
        fun currentKeys(): Map<String, IntRect> {
            val (bounds, nodes) = service.findKeyboardWindowInfo() ?: return emptyMap()
            return KeyboardGeometry.extractLetterNodeMap(nodes, bounds)
        }
        fun tapAndConfirm(key: IntRect, layer: KeyboardLayer): DigitTap {
            if (readFieldText(targetId)?.second != before) return DigitTap.Failed
            touchPointJittered(key)
            onTouch()
            return if (awaitFieldEquals(targetId, before + digit)) DigitTap.Typed(layer) else DigitTap.Failed
        }

        var keys = currentKeys()
        // Conferida a cada dígito: o Gboard pode voltar sozinho para as letras ("prime") no meio do número.
        when (KeyboardGeometry.gboardDigitStrategy(keys, digit, cal.hasNumberRow)) {
            KeyboardGeometry.GboardDigitStrategy.NODE -> {
                val layer = KeyboardGeometry.observedGboardDigitLayer(keys) ?: return DigitTap.Failed
                return tapAndConfirm(keys.getValue(digit.toString()), layer)
            }
            KeyboardGeometry.GboardDigitStrategy.NUMBER_ROW_GEOMETRY -> {
                val rect = KeyboardGeometry.computeCharKeyRect(digit, KeyboardLayer.ALPHA, cal) ?: return DigitTap.Failed
                return tapAndConfirm(rect, KeyboardLayer.ALPHA)
            }
            KeyboardGeometry.GboardDigitStrategy.LEGACY -> return DigitTap.Legacy
            KeyboardGeometry.GboardDigitStrategy.TOGGLE_SYMBOLS -> Unit
        }
        // O retângulo geométrico da última fileira varia com o Gboard e a barra de navegação.
        // Use a tecla anunciada pelo teclado aberto e releia a árvore depois do toque.
        val toggle = (keys["symbols"] ?: keys["symbols_more"]) ?: return DigitTap.Failed
        if (readFieldText(targetId)?.second != before) return DigitTap.Failed
        if (!service.clickBlocking(toggle.centerX.toFloat(), toggle.centerY.toFloat(), 50L)) return DigitTap.Failed
        lastTapAt = SystemClock.uptimeMillis()
        onTouch()
        var layer: KeyboardLayer?
        val deadline = SystemClock.uptimeMillis() + CHANGE_TIMEOUT_MS
        do {
            Thread.sleep(CHANGE_POLL_MS)
            keys = currentKeys()
            layer = KeyboardGeometry.observedGboardDigitLayer(keys)
        } while (layer != KeyboardLayer.SYMBOLS_1 && SystemClock.uptimeMillis() < deadline)
        if (layer != KeyboardLayer.SYMBOLS_1) return DigitTap.Failed
        val key = keys[digit.toString()] ?: return DigitTap.Failed
        return tapAndConfirm(key, KeyboardLayer.SYMBOLS_1)
    }

    private fun typeStandardChar(
        targetId: String?,
        ch: Char,
        neededLayer: KeyboardLayer,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        expected: StringBuilder,
        autoCapSupported: Boolean,
        getLayer: () -> KeyboardLayer,
        setLayer: (KeyboardLayer) -> Unit,
        getShift: () -> Boolean,
        setShift: (Boolean) -> Unit,
        onTouch: () -> Unit,
        onCorrection: () -> Unit
    ): Boolean {
        var targetLayer = neededLayer
        var caseFixes = 0
        for (attempt in 0..2) {
            val curLayer = getLayer()
            if (curLayer != targetLayer) {
                switchLayer(curLayer, targetLayer, cal, nodeMap, onTouch)
                setLayer(targetLayer)
            }

            if (targetLayer == KeyboardLayer.ALPHA && ch.isLetter()) {
                val needUpper = ch.isUpperCase()
                if (needUpper != getShift()) {
                    tapSpecialKey(SpecialKey.SHIFT, cal, nodeMap, onTouch)
                    Thread.sleep(SHIFT_SWITCH_MS)
                    setShift(needUpper)
                }
            }

            val rect = resolveCharRect(ch, targetLayer, cal, nodeMap) ?: return false
            touchPointJittered(rect)
            onTouch()

            // Letra/dígito não dispara autocorreção: dispensa a leitura extra de acomodação.
            val actual = awaitFieldChange(targetId, expected.toString(), settle = !ch.isLetterOrDigit()) ?: return false
            val wanted = expected.toString() + ch
            if (actual == wanted) {
                expected.append(ch)
                if (ch.isLetter()) {
                    setShift(false)
                } else if (ch == ' ') {
                    val prevNonSpace = expected.dropLast(1).lastOrNull()
                    setShift(autoCapSupported && prevNonSpace in listOf('.', '?', '!'))
                    if (getLayer() == KeyboardLayer.SYMBOLS_1 && cal.family == KeyboardFamily.GBOARD) {
                        setLayer(KeyboardLayer.ALPHA)
                    }
                }
                return true
            }

            Log.d(TAG, "divergencia de tecla camada=${getLayer()} tentativa=$attempt")

            // Caso 1: erro apenas de maiúscula/minúscula
            if (actual.length == expected.length + 1 &&
                actual.startsWith(expected.toString()) &&
                actual.last().equals(ch, ignoreCase = true)
            ) {
                tapSpecialKey(SpecialKey.BACKSPACE, cal, nodeMap, onTouch)
                onCorrection()
                awaitFieldEquals(targetId, expected.toString())
                // Depois do Backspace o Gboard recalcula a maiúscula automática sozinho (depois de
                // emoji ele não liga o Shift, mas ao apagar pode ligar): um Shift fixo a desfaria.
                // Alterna: na 1ª correção toca Shift; na 2ª confia no estado que o teclado recalculou.
                if (KeyboardGeometry.tapShiftOnCaseFix(caseFixes)) {
                    tapSpecialKey(SpecialKey.SHIFT, cal, nodeMap, onTouch)
                    Thread.sleep(SHIFT_SWITCH_MS)
                }
                caseFixes++
                setShift(ch.isUpperCase())
                continue
            }

            // Caso 2: autocorreção ao tocar Espaço ou Pontuação alterou a palavra anterior
            if ((ch == ' ' || ch in ".,!?;:") &&
                actual.length >= expected.length &&
                !actual.startsWith(expected.toString())
            ) {
                tapSpecialKey(SpecialKey.BACKSPACE, cal, nodeMap, onTouch)
                onCorrection()
                val afterUndo = awaitFieldChange(targetId, actual)
                if (afterUndo == expected.toString()) {
                    // Re-toca uma vez na mesma tecla de espaço/pontuação
                    touchPointJittered(rect)
                    onTouch()
                    val afterSecond = awaitFieldChange(targetId, expected.toString())
                    if (afterSecond == wanted) {
                        expected.append(ch)
                        if (ch == ' ') {
                            val prevNonSpace = expected.dropLast(1).lastOrNull()
                            setShift(autoCapSupported && prevNonSpace in listOf('.', '?', '!'))
                        }
                        return true
                    }
                }
                // Evita entregar texto errado ao verificador strict do envio.
                if (insertPointFallback(targetId, wanted)) {
                    expected.append(ch)
                    onCorrection()
                    return true
                }
                return false
            }

            // Caso 3: inseriu 1 caractere errado (camada dessincronizada ou tecla vizinha)
            if (actual.length == expected.length + 1 && actual.startsWith(expected.toString())) {
                val produced = actual.last()
                tapSpecialKey(SpecialKey.BACKSPACE, cal, nodeMap, onTouch)
                onCorrection()
                awaitFieldEquals(targetId, expected.toString())
                if (ch.isLetter() && produced.isDigit()) {
                    tapSpecialKey(SpecialKey.ALPHA_TOGGLE, cal, nodeMap, onTouch)
                    Thread.sleep(LAYER_SWITCH_MS)
                    setLayer(KeyboardLayer.ALPHA)
                } else if (ch.isDigit() && produced.isLetter()) {
                    tapSpecialKey(SpecialKey.SYMBOLS_TOGGLE, cal, nodeMap, onTouch)
                    Thread.sleep(LAYER_SWITCH_MS)
                    setLayer(KeyboardLayer.SYMBOLS_1)
                    targetLayer = KeyboardLayer.SYMBOLS_1
                }
                continue
            }

            // Caso 4: nada entrou (ex.: teclado fechou ou vírgula/ponto ocultos na barra inferior)
            if (actual == expected.toString()) {
                if (attempt == 0 && (ch == ',' || ch == '.') && getLayer() == KeyboardLayer.ALPHA) {
                    tapSpecialKey(SpecialKey.SYMBOLS_TOGGLE, cal, nodeMap, onTouch)
                    Thread.sleep(LAYER_SWITCH_MS)
                    setLayer(KeyboardLayer.SYMBOLS_1)
                    targetLayer = KeyboardLayer.SYMBOLS_1
                    continue
                }
                ensureKeyboardVisible(targetId)
                continue
            }

            // Divergência inesperada: restaura exatamente `expected` antes de tentar de novo
            insertPointFallback(targetId, expected.toString())
            onCorrection()
            awaitFieldEquals(targetId, expected.toString())
        }
        return false
    }

    private fun switchLayer(
        from: KeyboardLayer,
        to: KeyboardLayer,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        onTouch: () -> Unit
    ) {
        if (from == to) return
        when (from to to) {
            KeyboardLayer.ALPHA to KeyboardLayer.SYMBOLS_1 -> {
                tapSpecialKey(SpecialKey.SYMBOLS_TOGGLE, cal, nodeMap, onTouch)
                Thread.sleep(LAYER_SWITCH_MS)
            }
            KeyboardLayer.SYMBOLS_1 to KeyboardLayer.ALPHA,
            KeyboardLayer.SYMBOLS_2 to KeyboardLayer.ALPHA -> {
                tapSpecialKey(SpecialKey.ALPHA_TOGGLE, cal, nodeMap, onTouch)
                Thread.sleep(LAYER_SWITCH_MS)
            }
            KeyboardLayer.ALPHA to KeyboardLayer.SYMBOLS_2 -> {
                tapSpecialKey(SpecialKey.SYMBOLS_TOGGLE, cal, nodeMap, onTouch)
                Thread.sleep(LAYER_SWITCH_MS)
                tapSpecialKey(SpecialKey.SYMBOLS_MORE, cal, nodeMap, onTouch)
                Thread.sleep(LAYER_SWITCH_MS)
            }
            KeyboardLayer.SYMBOLS_1 to KeyboardLayer.SYMBOLS_2,
            KeyboardLayer.SYMBOLS_2 to KeyboardLayer.SYMBOLS_1 -> {
                tapSpecialKey(SpecialKey.SYMBOLS_MORE, cal, nodeMap, onTouch)
                Thread.sleep(LAYER_SWITCH_MS)
            }
        }
    }

    private fun resolveCharRect(
        ch: Char,
        layer: KeyboardLayer,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>
    ): IntRect? {
        if (layer != KeyboardLayer.ALPHA) {
            learned?.symbols?.get(ch)?.let { (l, x, y) ->
                if (l == layer.ordinal) return pointRect(x, y, cal)
            }
        }
        if (layer == KeyboardLayer.ALPHA && KeyboardGeometry.isReliableNodeMap(nodeMap)) {
            val key = when (ch) {
                ' ' -> "space"
                ',' -> ","
                '.' -> "."
                else -> ch.lowercaseChar().toString()
            }
            nodeMap[key]?.let { return it }
        }
        return KeyboardGeometry.computeCharKeyRect(ch, layer, cal)
    }

    private fun resolveSpecialRect(
        key: SpecialKey,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>
    ): IntRect {
        if (KeyboardGeometry.isReliableNodeMap(nodeMap)) {
            val mapKey = when (key) {
                SpecialKey.SHIFT -> "shift"
                SpecialKey.BACKSPACE -> "backspace"
                SpecialKey.SPACE -> "space"
                SpecialKey.SYMBOLS_TOGGLE -> "symbols"
                SpecialKey.ALPHA_TOGGLE -> "alpha"
                SpecialKey.ENTER -> "enter"
                SpecialKey.COMMA -> ","
                SpecialKey.PERIOD -> "."
                SpecialKey.SYMBOLS_MORE -> null
            }
            if (mapKey != null) {
                nodeMap[mapKey]?.let { return it }
            }
        }
        return KeyboardGeometry.computeSpecialKeyRect(key, cal)
    }

    private fun tapSpecialKey(
        key: SpecialKey,
        cal: KeyboardCalibration,
        nodeMap: Map<String, IntRect>,
        onTouch: () -> Unit
    ) {
        val rect = resolveSpecialRect(key, cal, nodeMap)
        touchPointJittered(rect)
        onTouch()
    }

    private fun touchPointJittered(rect: IntRect) {
        val pt = KeyboardGeometry.jitteredTouchPoint(rect) {
            Random.nextFloat() * 2f - 1f
        }
        // Pressão curta por obrigação: menor latência por tecla, ainda dentro do toque humano.
        val dwellMs = Random.nextLong(30L, 56L)
        lastTapAt = SystemClock.uptimeMillis()
        service.clickBlocking(pt.x, pt.y, dwellMs)
    }

    private fun ensureKeyboardVisible(targetId: String?): Pair<IntRect, List<KeyNodeInfo>>? {
        val deadline = SystemClock.uptimeMillis() + 2500L
        var tappedToOpen = false
        var secondTap = false
        while (SystemClock.uptimeMillis() < deadline) {
            val info = service.findKeyboardWindowInfo()
            if (info != null) return info

            val elapsed = 2500L - (deadline - SystemClock.uptimeMillis())
            if ((!tappedToOpen && elapsed >= 150L) || (!secondTap && elapsed >= 1100L)) {
                if (!tappedToOpen) tappedToOpen = true else secondTap = true
                val node = service.findTypingTarget()
                if (node != null && (targetId == null || node.viewIdResourceName == null || node.viewIdResourceName == targetId)) {
                    node.performAction(AccessibilityNodeInfo.ACTION_FOCUS)
                    node.performAction(AccessibilityNodeInfo.ACTION_CLICK)
                    val b = service.getNodeBounds(node)
                    if (b.isValid()) {
                        service.clickBlocking(b.centerX.toFloat(), b.centerY.toFloat(), 60L)
                    }
                }
            }
            Thread.sleep(150L)
        }
        return service.findKeyboardWindowInfo()
    }

    private fun readFieldText(targetId: String?): Pair<AccessibilityNodeInfo, String>? {
        for (attempt in 0..2) {
            val node = service.findTypingTarget()
            if (node == null) {
                if (attempt < 2) {
                    Thread.sleep(60L)
                    continue
                }
                return null
            }
            val tid = node.viewIdResourceName
            // O WhatsApp recria o nó da busca quando os resultados aparecem (Item 78, .26): vale o
            // mesmo campo pelo app e pelo id, não pela identidade do nó, senão a 1ª tecla sempre "falha".
            if (originalTypingTarget?.let { !KeyboardGeometry.sameTypingField(
                    it.packageName?.toString(), it.viewIdResourceName,
                    node.packageName?.toString(), node.viewIdResourceName) } == true) return null
            if (targetId != null && tid != null && tid != targetId) {
                return null
            }
            // Sem refresh o nó vem do cache de acessibilidade e o texto chega atrasado,
            // o que fazia o motor "corrigir" teclas que já tinham entrado.
            try { node.refresh() } catch (_: Exception) {}
            // A busca do WhatsApp guarda um espaço de largura zero (U+200B) junto do texto: sem tirar,
            // toda tecla parecia errada e as correções perdiam a tela de números ("6" virava "y").
            val text = service.readNodeTextWithoutHint(node).filterNot { it in INVISIBLE_CHARS }
            return node to (if (ghostText != null && text == ghostText) "" else text)
        }
        return null
    }

    /**
     * Espera o texto do campo deixar de ser [before] (o toque chegou ao app) e devolve o novo texto.
     * Depois da primeira mudança, dá uma leitura curta extra para pegar autocorreção encadeada.
     * Se nada mudar até o prazo, devolve o último texto lido (igual a [before]) ou null se o campo sumiu.
     */
    private fun awaitFieldChange(
        targetId: String?,
        before: String,
        timeoutMs: Long = CHANGE_TIMEOUT_MS,
        settle: Boolean = true
    ): String? {
        val deadline = SystemClock.uptimeMillis() + timeoutMs
        var last: String? = null
        while (true) {
            val now = readFieldText(targetId)?.second
            if (now != null) {
                last = now
                if (now != before) {
                    if (!settle) return now
                    Thread.sleep(CHANGE_SETTLE_MS)
                    return readFieldText(targetId)?.second ?: now
                }
            }
            if (SystemClock.uptimeMillis() >= deadline) return last
            Thread.sleep(CHANGE_POLL_MS)
        }
    }

    /** Espera o campo ficar exatamente igual a [want] (ex.: depois de um Backspace). */
    private fun awaitFieldEquals(targetId: String?, want: String, timeoutMs: Long = CHANGE_TIMEOUT_MS): Boolean {
        val deadline = SystemClock.uptimeMillis() + timeoutMs
        while (true) {
            if (readFieldText(targetId)?.second == want) return true
            if (SystemClock.uptimeMillis() >= deadline) return false
            Thread.sleep(CHANGE_POLL_MS)
        }
    }

    private fun insertPointFallback(targetId: String?, value: String): Boolean {
        val node = readFieldText(targetId)?.first ?: return false
        return service.setNodeTextAndMoveCursorToEnd(node, value)
    }

    private fun buildCalibrationKey(imePkg: String, kbBounds: IntRect): String =
        "v3_${imePkg}_${kbBounds.left}_${kbBounds.top}_${kbBounds.right}_${kbBounds.bottom}"

    private fun resolveCalibration(
        calKey: String,
        imePkg: String,
        kbBounds: IntRect,
        nodes: List<KeyNodeInfo>,
        nodeMap: Map<String, IntRect>,
        targetId: String?
    ): KeyboardCalibration {
        val family = KeyboardGeometry.detectKeyboardFamily(imePkg)
        prefs.getString(calKey, null)?.let { saved ->
            parseCalibration(saved, kbBounds, family)?.let { return it }
        }

        var area = KeyboardGeometry.resolveKeyAreaBounds(kbBounds, nodes, family)

        if (KeyboardGeometry.isReliableNodeMap(nodeMap)) {
            val hasNum = ('0'..'9').count { nodeMap.containsKey(it.toString()) } >= 8
            val hasCedilla = nodeMap.containsKey("ç")
            val cal = KeyboardCalibration(kbBounds, area, hasNum, hasCedilla, family, 0)
            saveCalibration(calKey, cal)
            return cal
        }

        // Micro-sonda silenciosa: identifica 4 vs 5 fileiras (barra numérica) e tecla 'ç'
        val baseText = readFieldText(targetId)?.second ?: ""
        var hasNumberRow = false
        for (probeShift in 0..2) {
            val probeCal = KeyboardCalibration(kbBounds, area, false, false, family)
            val probeRect = KeyboardGeometry.computeCharKeyRect('t', KeyboardLayer.ALPHA, probeCal) ?: break
            service.clickBlocking(probeRect.centerX.toFloat(), probeRect.centerY.toFloat(), 55L)
            val after1 = awaitFieldChange(targetId, baseText, 700L) ?: baseText
            if (after1.length > baseText.length && after1.startsWith(baseText)) {
                val insertedChar = after1[baseText.length]
                hasNumberRow = insertedChar.isDigit()
                val bsCal = KeyboardCalibration(kbBounds, area, hasNumberRow, false, family)
                val bsRect = KeyboardGeometry.computeSpecialKeyRect(SpecialKey.BACKSPACE, bsCal)
                service.clickBlocking(bsRect.centerX.toFloat(), bsRect.centerY.toFloat(), 55L)
                if (!awaitFieldEquals(targetId, baseText)) {
                    insertPointFallback(targetId, baseText)
                    awaitFieldEquals(targetId, baseText)
                }
                break
            }
            // Toque não produziu nada visível: garante que nenhum caractere atrasado fique no campo.
            if (readFieldText(targetId)?.second != baseText) {
                insertPointFallback(targetId, baseText)
                awaitFieldEquals(targetId, baseText)
            }
            val nextTop = (area.top + (kbBounds.height * 0.06f).toInt()).coerceAtMost(area.bottom - 160)
            if (nextTop <= area.top) break
            area = area.copy(top = nextTop)
        }

        // Sonda do fim da área de teclas: o nó do teclado pode terminar antes da última fileira
        // (visto no Gboard do Moto G22: área achatada, "?123" caía no Shift). Fica o candidato
        // em que um toque na letra 'b' (3ª fileira de letras) digita mesmo 'b'.
        run {
            val inset = (kbBounds.height * 0.015f).toInt()
            val candidates = listOf(
                kbBounds.bottom - inset,
                area.bottom,
                kbBounds.bottom - (kbBounds.height * 0.10f).toInt()
            ).distinct().filter { it > area.top + 160 }
            for (bottom in candidates) {
                val testArea = area.copy(bottom = bottom)
                val testCal = KeyboardCalibration(kbBounds, testArea, hasNumberRow, false, family)
                val r = KeyboardGeometry.computeCharKeyRect('b', KeyboardLayer.ALPHA, testCal) ?: continue
                service.clickBlocking(r.centerX.toFloat(), r.centerY.toFloat(), 45L)
                val after = awaitFieldChange(targetId, baseText, 700L) ?: baseText
                val produced = if (after.length == baseText.length + 1 && after.startsWith(baseText)) after.last() else null
                if (after != baseText) {
                    insertPointFallback(targetId, baseText)
                    awaitFieldEquals(targetId, baseText)
                }
                Log.i(TAG, "Sonda fim da area bottom=$bottom confirmouB=${produced?.lowercaseChar() == 'b'}")
                if (produced?.lowercaseChar() == 'b') {
                    area = testArea
                    break
                }
            }
        }

        var hasCedillaKey = false
        val totalRows = if (hasNumberRow) 5 else 4
        val alphaOffset = if (hasNumberRow) 1 else 0
        val rowH = area.height.toFloat() / totalRows
        val xCedilla = area.left + area.width * 0.95f
        val yCedilla = area.top + rowH * (alphaOffset + 1 + 0.5f)
        service.clickBlocking(xCedilla, yCedilla, 55L)
        val after2 = awaitFieldChange(targetId, baseText, 700L) ?: baseText
        if (after2.length > baseText.length && after2.startsWith(baseText)) {
            val insertedChar = after2[baseText.length]
            hasCedillaKey = insertedChar.lowercaseChar() == 'ç'
            val bsCal = KeyboardCalibration(kbBounds, area, hasNumberRow, hasCedillaKey, family)
            val bsRect = KeyboardGeometry.computeSpecialKeyRect(SpecialKey.BACKSPACE, bsCal)
            service.clickBlocking(bsRect.centerX.toFloat(), bsRect.centerY.toFloat(), 55L)
            if (!awaitFieldEquals(targetId, baseText)) {
                insertPointFallback(targetId, baseText)
                awaitFieldEquals(targetId, baseText)
            }
        }
        if (readFieldText(targetId)?.second != baseText) {
            insertPointFallback(targetId, baseText)
            awaitFieldEquals(targetId, baseText)
        }

        val cal = KeyboardCalibration(kbBounds, area, hasNumberRow, hasCedillaKey, family, 0)
        saveCalibration(calKey, cal)
        Log.i(
            TAG,
            "Calibracao salva ime=$imePkg bounds=${kbBounds.left},${kbBounds.top},${kbBounds.right},${kbBounds.bottom} " +
                "keyTop=${area.top} keyBottom=${area.bottom} numRow=$hasNumberRow cedilla=$hasCedillaKey"
        )
        return cal
    }

    private fun saveCalibration(key: String, cal: KeyboardCalibration) {
        val raw = "${cal.keyAreaBounds.top},${cal.keyAreaBounds.bottom},${cal.hasNumberRow},${cal.hasCedillaKey},${cal.symbolLayoutVariant}"
        prefs.edit().putString(key, raw).apply()
    }

    private fun parseCalibration(raw: String, kbBounds: IntRect, family: KeyboardFamily): KeyboardCalibration? {
        val parts = raw.split(',')
        if (parts.size < 5) return null
        val keyTop = parts[0].toIntOrNull() ?: return null
        val keyBottom = parts[1].toIntOrNull() ?: return null
        val hasNum = parts[2].toBooleanStrictOrNull() ?: return null
        val hasCedilla = parts[3].toBooleanStrictOrNull() ?: return null
        val symVariant = parts[4].toIntOrNull() ?: 0
        val area = IntRect(kbBounds.left, keyTop, kbBounds.right, keyBottom)
        if (!area.isValid()) return null
        return KeyboardCalibration(kbBounds, area, hasNum, hasCedilla, family, symVariant)
    }
}
