package com.esfera.agent.accessibility

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Path
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityWindowInfo
import com.esfera.agent.typing.ChatGuard
import com.esfera.agent.typing.IntRect
import com.esfera.agent.typing.KeyboardGeometry
import com.esfera.agent.typing.KeyNodeInfo
import com.esfera.agent.typing.NativeKeyboardTyper
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs

/**
 * Serviço de Acessibilidade Resiliente do Esfera v3.
 *
 * Fornece primitivas genéricas de controle remoto sobre o Android:
 * - Toques (click)
 * - Gestos e swipes (incluindo curvas multi-ponto Bézier)
 * - Digitação de texto direta em inputs focados
 * - Inspeção e clique em nós por ID ou Texto
 * - Leitura e dump serializado da árvore de Views
 * - Captura de tela (API 30+)
 * - Navegação do sistema (Back, Home, Recents)
 * - Abertura de aplicativos por packageName
 */
class EsferaAccessibilityService : AccessibilityService() {

    companion object {
        private const val TAG = "EsferaAccessibility"
        private const val TYPING_TAG = "EsferaTyping"

        @Volatile
        var instance: EsferaAccessibilityService? = null
            private set

        fun isRunning(): Boolean = instance != null
    }

    private val json = Json { ignoreUnknownKeys = true; prettyPrint = false }
    private val mainHandler by lazy { Handler(Looper.getMainLooper()) }

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        Log.i(TAG, "EsferaAccessibilityService CONECTADO e operacional")
    }

    override fun onDestroy() {
        Log.w(TAG, "EsferaAccessibilityService DESTRUÍDO")
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }

    override fun onInterrupt() {
        Log.w(TAG, "EsferaAccessibilityService INTERROMPIDO")
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // Eventos são monitorados passivamente. Não bloqueia a pipeline.
    }

    // ================================================================
    // PRIMITIVAS DE TOQUE E GESTO (dispatchGesture)
    // ================================================================

    /**
     * Executa toque físico (tap) em coordenadas absolutas de tela (X, Y).
     */
    fun click(x: Float, y: Float, durationMs: Long = 80L, callback: ((Boolean) -> Unit)? = null): Boolean {
        val path = Path().apply {
            moveTo(x, y)
        }
        val stroke = GestureDescription.StrokeDescription(path, 0, durationMs.coerceAtLeast(10L))
        val gesture = GestureDescription.Builder().addStroke(stroke).build()
        return dispatchGesture(gesture, object : GestureResultCallback() {
            override fun onCompleted(gestureDescription: GestureDescription?) {
                callback?.invoke(true)
            }
            override fun onCancelled(gestureDescription: GestureDescription?) {
                callback?.invoke(false)
            }
        }, mainHandler)
    }

    /**
     * Executa toque físico bloqueando até o sistema confirmar conclusão ou cancelamento.
     * Deve ser chamado fora da Main Thread.
     */
    fun clickBlocking(x: Float, y: Float, durationMs: Long = 65L, timeoutMs: Long = 2000L): Boolean {
        if (Looper.myLooper() == Looper.getMainLooper()) return false
        val latch = CountDownLatch(1)
        val ok = AtomicBoolean(false)
        val dispatched = click(x, y, durationMs) { result ->
            ok.set(result)
            latch.countDown()
        }
        if (!dispatched) return false
        latch.await(timeoutMs, TimeUnit.MILLISECONDS)
        return ok.get()
    }

    /**
     * Executa pressão longa seguida de arrasto contínuo (ex.: popup de acentos no teclado nativo).
     * Deve ser chamado fora da Main Thread.
     */
    fun longPressAndDragBlocking(
        startX: Float,
        startY: Float,
        holdMs: Long,
        endX: Float,
        endY: Float,
        dragMs: Long = 160L,
        timeoutMs: Long = 3500L
    ): Boolean {
        if (Looper.myLooper() == Looper.getMainLooper()) return false
        val latch = CountDownLatch(1)
        val ok = AtomicBoolean(false)
        val sameSpot = abs(startX - endX) < 1f && abs(startY - endY) < 1f

        if (sameSpot) {
            val path = Path().apply { moveTo(startX, startY) }
            val stroke = GestureDescription.StrokeDescription(path, 0L, holdMs.coerceAtLeast(100L))
            val gesture = GestureDescription.Builder().addStroke(stroke).build()
            val dispatched = dispatchGesture(gesture, object : GestureResultCallback() {
                override fun onCompleted(g: GestureDescription?) {
                    ok.set(true)
                    latch.countDown()
                }
                override fun onCancelled(g: GestureDescription?) {
                    ok.set(false)
                    latch.countDown()
                }
            }, mainHandler)
            if (!dispatched) return false
            latch.await(timeoutMs, TimeUnit.MILLISECONDS)
            return ok.get()
        }

        // Gesto ÚNICO: dedo parado na tecla (vaivém de 1 px, abaixo da tolerância de toque do teclado)
        // durante a pressão curta e depois o arraste até o acento. O tempo de um traço se distribui
        // pelo comprimento do caminho, então o trecho parado recebe comprimento proporcional à pressão.
        // Dois gestos encadeados (continueStroke) não seguravam: o Gboard lia como digitação por deslize.
        run {
            val hold = holdMs.coerceAtLeast(100L)
            val drag = dragMs.coerceAtLeast(30L)
            val dragLen = kotlin.math.hypot(endX - startX, endY - startY).coerceAtLeast(1f)
            val holdLen = dragLen * hold / drag
            val path = Path().apply {
                moveTo(startX, startY)
                var drawn = 0f
                var right = true
                while (drawn < holdLen) {
                    val step = minOf(1f, holdLen - drawn)
                    lineTo(if (right) startX + step else startX, startY)
                    right = !right
                    drawn += step
                }
                lineTo(endX, endY)
            }
            val stroke = GestureDescription.StrokeDescription(path, 0L, hold + drag)
            val gesture = GestureDescription.Builder().addStroke(stroke).build()
            val dispatched = dispatchGesture(gesture, object : GestureResultCallback() {
                override fun onCompleted(g: GestureDescription?) {
                    ok.set(true)
                    latch.countDown()
                }
                override fun onCancelled(g: GestureDescription?) {
                    ok.set(false)
                    latch.countDown()
                }
            }, mainHandler)
            if (!dispatched) return false
            latch.await(timeoutMs, TimeUnit.MILLISECONDS)
            return ok.get()
        }
    }

    /**
     * Executa gesto linear (swipe) de (startX, startY) até (endX, endY).
     */
    fun swipe(
        startX: Float,
        startY: Float,
        endX: Float,
        endY: Float,
        durationMs: Long = 300L,
        callback: ((Boolean) -> Unit)? = null
    ): Boolean {
        val path = Path().apply {
            moveTo(startX, startY)
            lineTo(endX, endY)
        }
        val stroke = GestureDescription.StrokeDescription(path, 0, durationMs.coerceAtLeast(50L))
        val gesture = GestureDescription.Builder().addStroke(stroke).build()
        return dispatchGesture(gesture, object : GestureResultCallback() {
            override fun onCompleted(gestureDescription: GestureDescription?) {
                callback?.invoke(true)
            }
            override fun onCancelled(gestureDescription: GestureDescription?) {
                callback?.invoke(false)
            }
        }, null)
    }

    /**
     * Executa trajetória curva através de lista de pontos (ex: Curvas de Bézier cúbicas geradas em C++).
     */
    fun gestureCurve(
        points: List<Pair<Float, Float>>,
        durationMs: Long = 350L,
        callback: ((Boolean) -> Unit)? = null
    ): Boolean {
        if (points.isEmpty()) return false
        val path = Path().apply {
            moveTo(points[0].first, points[0].second)
            for (i in 1 until points.size) {
                lineTo(points[i].first, points[i].second)
            }
        }
        val stroke = GestureDescription.StrokeDescription(path, 0, durationMs.coerceAtLeast(50L))
        val gesture = GestureDescription.Builder().addStroke(stroke).build()
        return dispatchGesture(gesture, object : GestureResultCallback() {
            override fun onCompleted(gestureDescription: GestureDescription?) {
                callback?.invoke(true)
            }
            override fun onCancelled(gestureDescription: GestureDescription?) {
                callback?.invoke(false)
            }
        }, null)
    }

    // ================================================================
    // DIGITAÇÃO E MANIPULAÇÃO DE NÓS (AccessibilityNodeInfo)
    // ================================================================

    /**
     * Digita texto no campo atualmente focado (ou primeiro campo editável da tela).
     */
    fun inputText(text: String): Boolean {
        val root = rootInActiveWindow ?: return false
        val focused = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
        if (focused != null && focused.isEditable) {
            val args = Bundle().apply {
                putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text)
            }
            return focused.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        }

        // Se não houver campo com foco explícito, procura o primeiro nó editável
        val editableNode = findFirstEditable(root)
        if (editableNode != null) {
            editableNode.performAction(AccessibilityNodeInfo.ACTION_FOCUS)
            val args = Bundle().apply {
                putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text)
            }
            return editableNode.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        }
        return false
    }

    // ================================================================
    // DIGITAÇÃO HUMANA TECLA A TECLA (pedida pelo Desktop via TypeTextReceiver)
    // ================================================================

    private val typingLock = Any()

    @Volatile
    private var typingActive = false

    fun isTyping(): Boolean = typingActive

    /**
     * Digita [text] no campo focado (ou no primeiro editável da tela), um code point por vez,
     * esperando `delays[i]` ms antes da tecla i (cronograma do modelo psicomotor do Desktop).
     * Roda em thread própria; o fim vai para o logcat (tag EsferaTyping): "TYPED <id> OK|FAIL".
     * Devolve o código de resultado do broadcast: 1 aceito, 3 sem campo editável, 5 ocupado.
     */
    fun typeHumanAsync(id: String, text: String, delays: List<Long>, clear: Boolean): Int {
        synchronized(typingLock) {
            if (typingActive) return 5
            if (findTypingTarget() == null) return 3
            typingActive = true
        }
        Thread({
            try {
                typeHumanBlocking(id, text, delays, clear)
            } catch (e: Throwable) {
                Log.w(TYPING_TAG, "TYPED $id FAIL via=acessibilidade ${e.javaClass.simpleName}")
            } finally {
                typingActive = false
            }
        }, "esfera-typing").start()
        return 1
    }

    /** Mapeia acentos e símbolos do teclado nativo em thread própria (mesma trava da digitação). */
    fun mapKeyboardAsync(id: String, reset: Boolean = false): Int {
        synchronized(typingLock) {
            if (typingActive) return 5
            if (findTypingTarget() == null) return 3
            typingActive = true
        }
        Thread({
            try {
                NativeKeyboardTyper(this).mapKeyboard(id, reset)
            } catch (e: Throwable) {
                Log.w(TYPING_TAG, "MAPA $id FAIL ${e.javaClass.simpleName}: ${e.message}")
            } finally {
                typingActive = false
            }
        }, "esfera-map").start()
        return 1
    }

    internal fun findTypingTarget(): AccessibilityNodeInfo? {
        rootInActiveWindow?.let { root ->
            val focused = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
            if (focused != null && focused.isEditable) return focused
            findFirstEditable(root)?.let { return it }
        }
        val winList = try { windows } catch (_: Exception) { null } ?: return null
        for (win in winList) {
            if (win.type != AccessibilityWindowInfo.TYPE_APPLICATION) continue
            val root = win.root ?: continue
            val focused = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
            if (focused != null && focused.isEditable) return focused
            findFirstEditable(root)?.let { return it }
        }
        return null
    }

    internal fun readNodeTextWithoutHint(node: AccessibilityNodeInfo): String {
        val current = node.text?.toString() ?: ""
        val hint = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) node.hintText?.toString() else null
        val showingHint = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && node.isShowingHintText) ||
            (hint != null && hint.isNotEmpty() && current == hint)
        return if (showingHint) "" else current
    }

    internal fun setNodeTextAndMoveCursorToEnd(node: AccessibilityNodeInfo, value: String): Boolean {
        val args = Bundle().apply {
            putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, value)
        }
        // Desde o Android 8 (minSdk do agente) o ACTION_SET_TEXT já põe o cursor no fim.
        // NÃO chamar ACTION_SET_SELECTION: no campo do WhatsApp ele abre as alças de seleção e
        // derruba o app (ArrayIndexOutOfBounds em Editor.PositionListener, visto em 19/11).
        return node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
    }

    internal fun pasteGraphemeFallback(node: AccessibilityNodeInfo, grapheme: String): Boolean {
        val latch = CountDownLatch(1)
        val ok = AtomicBoolean(false)
        mainHandler.post {
            try {
                val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                cm.setPrimaryClip(ClipData.newPlainText("esfera_emoji", grapheme))
                ok.set(node.performAction(AccessibilityNodeInfo.ACTION_PASTE))
            } catch (_: Exception) {
                ok.set(false)
            } finally {
                latch.countDown()
            }
        }
        latch.await(1500L, TimeUnit.MILLISECONDS)
        return ok.get()
    }

    internal fun findKeyboardWindowInfo(): Pair<IntRect, List<KeyNodeInfo>>? {
        val winList = try { windows } catch (_: Exception) { null } ?: return null
        val systemWindows = winList.filter { it.type == AccessibilityWindowInfo.TYPE_SYSTEM }.map {
            val sr = Rect()
            it.getBoundsInScreen(sr)
            IntRect(sr.left, sr.top, sr.right, sr.bottom)
        }
        for (win in winList) {
            if (win.type != AccessibilityWindowInfo.TYPE_INPUT_METHOD) continue
            val r = Rect()
            win.getBoundsInScreen(r)
            val kbRect = KeyboardGeometry.clipKeyboardAboveNavigation(
                IntRect(r.left, r.top, r.right, r.bottom), systemWindows, screenBottomPx(), imeNavStripPx()
            )
            if (kbRect.width < 200 || kbRect.height < 160) continue
            val nodes = mutableListOf<KeyNodeInfo>()
            win.root?.let { rootNode ->
                collectKeyNodes(rootNode, nodes, 0)
            }
            return kbRect to nodes
        }
        return null
    }

    /** Fim real da tela (inclui a barra de navegação). */
    private fun screenBottomPx(): Int = try {
        val wm = getSystemService(Context.WINDOW_SERVICE) as android.view.WindowManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) wm.maximumWindowMetrics.bounds.bottom
        else DisplayMetrics().also { @Suppress("DEPRECATION") wm.defaultDisplay.getRealMetrics(it) }.heightPixels
    } catch (_: Exception) { 0 }

    /**
     * Navegação por gestos no Android 13+: o teclado desenha a faixa da barra (voltar/esconder) dentro da
     * própria janela, sem janela de sistema por cima. Altura dessa faixa; 0 nos outros casos.
     */
    private fun imeNavStripPx(): Int {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return 0
        val gestures = try { Settings.Secure.getInt(contentResolver, "navigation_mode", 0) == 2 } catch (_: Exception) { false }
        if (!gestures) return 0
        val res = android.content.res.Resources.getSystem()
        for (name in listOf("navigation_bar_frame_height", "navigation_bar_height")) {
            val id = res.getIdentifier(name, "dimen", "android")
            if (id != 0) {
                val px = try { res.getDimensionPixelSize(id) } catch (_: Exception) { 0 }
                if (px > 0) return px
            }
        }
        return 0
    }

    private fun collectKeyNodes(
        node: AccessibilityNodeInfo,
        out: MutableList<KeyNodeInfo>,
        depth: Int
    ) {
        if (depth > 12 || out.size >= 200) return
        if (depth == 0 || node.isVisibleToUser) {
            val r = Rect()
            node.getBoundsInScreen(r)
            val bounds = IntRect(r.left, r.top, r.right, r.bottom)
            if (bounds.isValid()) {
                out.add(
                    KeyNodeInfo(
                        text = node.text?.toString() ?: "",
                        contentDesc = node.contentDescription?.toString() ?: "",
                        viewId = node.viewIdResourceName ?: "",
                        bounds = bounds
                    )
                )
            }
        }
        for (i in 0 until node.childCount) {
            if (out.size >= 200) break
            val child = node.getChild(i) ?: continue
            collectKeyNodes(child, out, depth + 1)
        }
    }

    internal fun currentDefaultImePackage(): String? {
        return try {
            Settings.Secure.getString(contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD)
                ?.substringBefore('/')
                ?.takeIf { it.isNotBlank() }
        } catch (_: Exception) {
            null
        }
    }

    internal fun getNodeBounds(node: AccessibilityNodeInfo): IntRect {
        val r = Rect()
        node.getBoundsInScreen(r)
        return IntRect(r.left, r.top, r.right, r.bottom)
    }

    private fun typeHumanBlocking(id: String, text: String, delays: List<Long>, clear: Boolean) {
        NativeKeyboardTyper(this).typeHuman(id, text, delays, clear)
    }

    private fun findFirstEditable(node: AccessibilityNodeInfo?): AccessibilityNodeInfo? {
        if (node == null) return null
        if (node.isEditable) return node
        for (i in 0 until node.childCount) {
            val child = node.getChild(i)
            val found = findFirstEditable(child)
            if (found != null) return found
        }
        return null
    }

    /**
     * Localiza nó pelo viewId (ex: "com.whatsapp:id/send") e aciona ACTION_CLICK.
     */
    fun clickNodeById(viewId: String): Boolean {
        val root = rootInActiveWindow ?: return false
        val nodes = root.findAccessibilityNodeInfosByViewId(viewId)
        for (node in nodes) {
            if (performClickOnNodeOrParent(node)) {
                return true
            }
        }
        return false
    }

    /**
     * Localiza nó por correspondência de texto e aciona ACTION_CLICK.
     */
    fun clickNodeByText(text: String, exact: Boolean = false): Boolean {
        val root = rootInActiveWindow ?: return false
        val nodes = root.findAccessibilityNodeInfosByText(text)
        for (node in nodes) {
            val nodeText = node.text?.toString() ?: ""
            if (exact && !nodeText.equals(text, ignoreCase = true)) {
                continue
            }
            if (performClickOnNodeOrParent(node)) {
                return true
            }
        }
        return false
    }

    private fun performClickOnNodeOrParent(node: AccessibilityNodeInfo?): Boolean {
        var current = node
        while (current != null) {
            if (current.isClickable) {
                return current.performAction(AccessibilityNodeInfo.ACTION_CLICK)
            }
            current = current.parent
        }
        return false
    }

    // ================================================================
    // DUMP DA ÁRVORE DE VIEWS (INSPEÇÃO E VISÃO REMOTA)
    // ================================================================

    @Serializable
    data class NodeDump(
        val className: String = "",
        val viewId: String = "",
        val text: String = "",
        val contentDesc: String = "",
        val packageName: String = "",
        val isClickable: Boolean = false,
        val isEditable: Boolean = false,
        val isEnabled: Boolean = false,
        val bounds: List<Int> = emptyList(),
        val children: List<NodeDump> = emptyList()
    )

    /**
     * Exporta a hierarquia completa de nós visíveis da tela em JSON.
     */
    /**
     * Árvore da janela ativa em XML no MESMO formato do `uiautomator dump` (node, resource-id,
     * text, bounds...). O Desktop usa isto no lugar do uiautomator, que leva ~5 s em aparelhos
     * fracos; aqui sai em fração de segundo. Devolve null sem janela ativa.
     */
    /**
     * Trava da conversa: lê o WhatsApp da tela ativa e diz se a conversa aberta é a do número
     * [expect]. null = provada; senão o motivo (grupo, outro_numero, contato_com_nome...).
     */
    fun conversationMismatch(expect: String): String? {
        val root = rootInActiveWindow ?: return "tela_ilegivel"
        val nodes = ArrayList<ChatGuard.Node>(256)
        fun walk(node: AccessibilityNodeInfo?, depth: Int) {
            if (node == null || depth > 40 || nodes.size > 4000) return
            if (ChatGuard.isWhatsAppPackage(node.packageName?.toString()) && node.isVisibleToUser) {
                nodes.add(ChatGuard.Node(
                    node.viewIdResourceName ?: "",
                    node.text?.toString() ?: "",
                    node.contentDescription?.toString() ?: "",
                ))
            }
            for (i in 0 until node.childCount) walk(node.getChild(i), depth + 1)
        }
        walk(root, 0)
        return ChatGuard.check(nodes, expect)
    }

    fun dumpUiXml(): String? {
        val root = rootInActiveWindow ?: return null
        val sb = StringBuilder(32 * 1024)
        sb.append("<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation=\"0\">")
        appendXmlNode(sb, root, 0, 0)
        sb.append("</hierarchy>")
        return sb.toString()
    }

    private fun xmlEscape(sb: StringBuilder, v: CharSequence?) {
        if (v == null) return
        for (ch in v) {
            when (ch) {
                '&' -> sb.append("&amp;")
                '<' -> sb.append("&lt;")
                '>' -> sb.append("&gt;")
                '"' -> sb.append("&quot;")
                '\'' -> sb.append("&apos;")
                '\n' -> sb.append("&#10;")
                '\r' -> {}
                else -> sb.append(ch)
            }
        }
    }

    private fun appendXmlNode(sb: StringBuilder, node: AccessibilityNodeInfo, index: Int, depth: Int) {
        if (depth > 80) return
        // Igual ao uiautomator: nada fora da tela (páginas vizinhas do ViewPager, itens rolados).
        if (!node.isVisibleToUser) return
        val r = Rect()
        node.getBoundsInScreen(r)
        sb.append("<node index=\"").append(index).append("\" text=\"")
        xmlEscape(sb, node.text)
        sb.append("\" resource-id=\"")
        xmlEscape(sb, node.viewIdResourceName)
        sb.append("\" class=\"")
        xmlEscape(sb, node.className)
        sb.append("\" package=\"")
        xmlEscape(sb, node.packageName)
        sb.append("\" content-desc=\"")
        xmlEscape(sb, node.contentDescription)
        sb.append("\" clickable=\"").append(node.isClickable)
        sb.append("\" enabled=\"").append(node.isEnabled)
        sb.append("\" focused=\"").append(node.isFocused)
        sb.append("\" editable=\"").append(node.isEditable)
        sb.append("\" bounds=\"[").append(r.left).append(',').append(r.top).append("][")
            .append(r.right).append(',').append(r.bottom).append("]\">")
        for (i in 0 until node.childCount) {
            val child = node.getChild(i) ?: continue
            appendXmlNode(sb, child, i, depth + 1)
        }
        sb.append("</node>")
    }

    fun dumpNodeTree(): String {
        val root = rootInActiveWindow ?: return "{}"
        val tree = serializeNode(root)
        return try {
            json.encodeToString(tree)
        } catch (e: Exception) {
            "{}"
        }
    }

    private fun serializeNode(node: AccessibilityNodeInfo?): NodeDump {
        if (node == null) return NodeDump()
        val bounds = Rect()
        node.getBoundsInScreen(bounds)

        val children = mutableListOf<NodeDump>()
        for (i in 0 until node.childCount) {
            node.getChild(i)?.let { child ->
                children.add(serializeNode(child))
            }
        }

        return NodeDump(
            className = node.className?.toString() ?: "",
            viewId = node.viewIdResourceName ?: "",
            text = node.text?.toString() ?: "",
            contentDesc = node.contentDescription?.toString() ?: "",
            packageName = node.packageName?.toString() ?: "",
            isClickable = node.isClickable,
            isEditable = node.isEditable,
            isEnabled = node.isEnabled,
            bounds = listOf(bounds.left, bounds.top, bounds.right, bounds.bottom),
            children = children
        )
    }

    // ================================================================
    // CAPTURA DE TELA E NAVEGAÇÃO DO SISTEMA
    // ================================================================

    /**
     * Captura screenshot na API 30+ (Android 11+). Em versões inferiores devolve null.
     */
    fun takeScreenShotCompat(callback: (Bitmap?) -> Unit) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            takeScreenshot(
                Display.DEFAULT_DISPLAY,
                mainExecutor,
                object : TakeScreenshotCallback {
                    override fun onSuccess(screenshotResult: ScreenshotResult) {
                        val hardwareBuffer = screenshotResult.hardwareBuffer
                        val colorSpace = screenshotResult.colorSpace
                        val bitmap = Bitmap.wrapHardwareBuffer(hardwareBuffer, colorSpace)
                        hardwareBuffer.close()
                        callback(bitmap)
                    }

                    override fun onFailure(errorCode: Int) {
                        Log.w(TAG, "takeScreenshot falhou com código: $errorCode")
                        callback(null)
                    }
                }
            )
        } else {
            callback(null)
        }
    }

    fun openApp(packageName: String): Boolean {
        return try {
            val intent = packageManager.getLaunchIntentForPackage(packageName)
            if (intent != null) {
                intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                startActivity(intent)
                true
            } else {
                false
            }
        } catch (e: Exception) {
            Log.e(TAG, "Falha ao abrir app $packageName: ${e.message}")
            false
        }
    }

    fun pressBack(): Boolean = performGlobalAction(GLOBAL_ACTION_BACK)
    fun pressHome(): Boolean = performGlobalAction(GLOBAL_ACTION_HOME)
    fun pressRecents(): Boolean = performGlobalAction(GLOBAL_ACTION_RECENTS)
    fun pressNotifications(): Boolean = performGlobalAction(GLOBAL_ACTION_NOTIFICATIONS)
}
