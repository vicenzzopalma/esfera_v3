package com.esfera.agent

import android.app.Activity
import android.content.ComponentName
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.graphics.Color
import android.os.SystemClock
import android.text.InputType
import android.util.Log
import android.view.Gravity
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import com.esfera.agent.accessibility.EsferaAccessibilityService

/**
 * Assistente de primeira execução: deixa o agente "indestrutível" sem depender
 * de o usuário saber configurar nada.
 *
 * Camadas de sobrevivência (todas acionadas aqui):
 *  1. Agenda BootJobService (JobScheduler setPersisted) + KeepAliveReceiver (AlarmManager).
 *  2. Pede "Sem restrição de bateria" (senão o Android mata o serviço em minutos).
 *  3. Leva o usuário a ativar o Device Admin (e, em seguida, o dono aplica
 *     `dpm set-device-owner` via ADB para travar como Device Owner — app não
 *     desinstalável e imune a otimização de bateria, sem root).
 *  4. Inicia o agente em foreground.
 *
 * Nota: se o aparelho estiver ROOTEADO e o app instalado em /system/priv-app,
 * as camadas acima são redundantes mas inofensivas — o app já é de sistema.
 */
class MainActivity : AppCompatActivity() {
    companion object {
        private const val REQ_IGNORE_BATTERY = 1001
        private const val REQ_DEVICE_ADMIN = 1002
        const val EXTRA_MAP_KEYBOARD = "map_keyboard"
        private const val MAP_TIMEOUT_MS = 230_000L
    }

    /**
     * Tela de ajuste do teclado (pedida pelo Desktop ao conectar o aparelho): um campo de texto
     * próprio do agente, igual ao da conversa do WhatsApp, onde o mapeamento de acentos e símbolos
     * roda sem tocar em conversa nenhuma. Fecha sozinha ao terminar.
     */
    private fun startKeyboardMapping(id: String, reset: Boolean) {
        val edit = EditText(this).apply {
            hint = "Esfera: ajustando o teclado"
            inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_CAP_SENTENCES or
                InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                InputType.TYPE_TEXT_FLAG_AUTO_CORRECT
            setTextColor(Color.BLACK)
            setPadding(32, 48, 32, 48)
        }
        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.WHITE)
            addView(edit, FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT,
                Gravity.TOP
            ))
        }
        setContentView(root)
        window.setSoftInputMode(
            WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE or
                WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE
        )
        edit.requestFocus()
        val imm = getSystemService(INPUT_METHOD_SERVICE) as InputMethodManager
        edit.postDelayed({ imm.showSoftInput(edit, InputMethodManager.SHOW_IMPLICIT) }, 250)

        val started = SystemClock.uptimeMillis()
        edit.postDelayed(object : Runnable {
            var launched = false
            override fun run() {
                val svc = EsferaAccessibilityService.instance
                if (!launched) {
                    if (svc == null) {
                        Log.w("EsferaTyping", "MAPA $id FAIL servico de acessibilidade inativo")
                        finish()
                        return
                    }
                    val r = svc.mapKeyboardAsync(id, reset)
                    if (r != 1) {
                        Log.w("EsferaTyping", "MAPA $id FAIL agente ocupado ou sem campo (codigo $r)")
                        finish()
                        return
                    }
                    launched = true
                } else if (svc == null || !svc.isTyping() || SystemClock.uptimeMillis() - started > MAP_TIMEOUT_MS) {
                    finish()
                    return
                }
                edit.postDelayed(this, 500)
            }
        }, 1200)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        if (intent?.getBooleanExtra(EXTRA_MAP_KEYBOARD, false) == true) {
            startKeyboardMapping(intent.getStringExtra("id") ?: "sem-id", intent.getBooleanExtra("reset", false))
            return
        }

        // 1. Agenda autostart (idempotente).
        BootJobService.schedule(this)
        KeepAliveReceiver.schedule(this)

        // 2. Bateria sem restrição.
        requestBatteryWhiteList()

        // 3. Device Admin (preparação para Device Owner).
        requestDeviceAdmin()

        // 4. Sobe o agente em foreground.
        val svc = Intent(this, EsferaAgentService::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            startForegroundService(svc)
        } else {
            startService(svc)
        }

        // Toast removido para evitar popups intermitentes na tela
        finish()
    }

    private fun requestBatteryWhiteList() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            val pm = getSystemService(POWER_SERVICE) as android.os.PowerManager
            val pkg = packageName
            if (!pm.isIgnoringBatteryOptimizations(pkg)) {
                try {
                    val i = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS)
                    i.data = Uri.parse("package:$pkg")
                    startActivityForResult(i, REQ_IGNORE_BATTERY)
                } catch (e: Exception) {
                    // fallback: abre a tela geral de bateria
                    try {
                        startActivity(Intent(Settings.ACTION_SETTINGS))
                    } catch (_: Exception) { }
                }
            }
        }
    }

    private fun requestDeviceAdmin() {
        val admin = ComponentName(this, AdminReceiver::class.java)
        val dm = getSystemService(android.app.admin.DevicePolicyManager::class.java)
        if (dm != null && !dm.isAdminActive(admin)) {
            val i = Intent(android.app.admin.DevicePolicyManager.ACTION_ADD_DEVICE_ADMIN)
            i.putExtra(android.app.admin.DevicePolicyManager.EXTRA_DEVICE_ADMIN, admin)
            i.putExtra(android.app.admin.DevicePolicyManager.EXTRA_ADD_EXPLANATION,
                "O Esfera Agent precisa de privilégios de administrador para permanecer ativo e rastreável.")
            try {
                startActivityForResult(i, REQ_DEVICE_ADMIN)
            } catch (_: Exception) { }
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_DEVICE_ADMIN && resultCode == Activity.RESULT_OK) {
            // Usuário ativou o admin. O dono deve aplicar Device Owner via ADB:
            //   adb shell dpm set-device-owner com.esfera.agent/.AdminReceiver
            Toast.makeText(this, "Administrador ativo. Para travar como Device Owner, rode o script setup_esfera_device.bat no PC.", Toast.LENGTH_LONG).show()
        }
        finish()
    }
}
