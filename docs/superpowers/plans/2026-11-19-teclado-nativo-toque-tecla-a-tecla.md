# Plano de Implementação: Remoção do Teclado Próprio e Motor de Toque Tecla a Tecla no Teclado Nativo

**Data:** 2026-11-19
**Objetivo:** Remover integralmente o teclado próprio `EsferaKeyboardService`, restaurar automaticamente o teclado nativo original dos aparelhos e implementar digitação tecla a tecla por toques físicos (`dispatchGesture`) no teclado nativo aberto na tela, com inserção pontual apenas para emojis.

## Tarefas
1. Salvar este plano e remover `EsferaKeyboardService` (`EsferaKeyboardService.kt`, `esfera_keyboard.xml`, manifesto e `TypeTextReceiver.kt`), subindo o APK para `versionCode = 5` / `versionName = "1.0.4"` e adicionando `junit:junit:4.13.2` para testes JVM.
2. Criar módulo puro `KeyboardGeometry.kt` (`src-agent/.../typing/KeyboardGeometry.kt`) e suíte de testes unitários JVM (`KeyboardGeometryTest.kt`).
3. Criar `NativeKeyboardTyper.kt` (`src-agent/.../typing/NativeKeyboardTyper.kt`) e integrar com `EsferaAccessibilityService.kt` (primitivas síncronas `clickBlocking`, `longPressAndDragBlocking`, leitura de janela `TYPE_INPUT_METHOD`, calibração em cache e malha fechada por grafema).
4. Remover lógica de IME próprio do Rust (`adb_manager.rs`, `dispatcher.rs`) e substituir por `ensure_native_keyboard_restored` (com seleção de teclado nativo via `ime list -s` / `enabled_input_methods` e `ime reset`, além de `wait_agent_typing` com deadline dinâmico).
5. Compilar o APK release (Gradle `--no-daemon --max-workers=1`), assinar com `apksigner`, validar manifesto/versão (`versionCode=5`, sem `EsferaKeyboardService`), distribuir cópias idênticas e rodar `cargo test --lib -j 1`.
6. Validar ao vivo exclusivamente no Moto G22 de teste (`ro.serialno = 0082925603`, nunca em produção e nunca disparando em conversa de cliente) com frase completa PT-BR + emoji e dígitos.
7. Atualizar `RELATORIO_TECLADO.md` e `D:\OBSIDIAN\projetos\esfera-v3.md`, mantendo os 3 arquivos pré-existentes (`db.rs`, `konfiansa_history.rs`, `retorno_negociador.rs`) intocados e concluindo com "não compilado" para o desktop.
