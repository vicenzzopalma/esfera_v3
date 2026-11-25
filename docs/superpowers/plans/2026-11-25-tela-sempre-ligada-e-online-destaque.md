# Tela 100% Ligada (USB + Wi-Fi) e Destaque Online na Régua Ao Vivo — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Manter a tela 100% ligada em todos os celulares online (USB e Wi-Fi na bateria) enquanto o Esfera v3 estiver aberto, restaurar ao fechar e destacar os celulares online primeiro em ordem numérica no seletor da Régua Ao Vivo.

**Architecture:** Um vigia dedicado `start_screen_keep_awake` no `adb_manager.rs` (registrado no setup do Tauri em `lib.rs`, com hook de restauração no encerramento do app) aplica `svc power stayon true` + `settings put system screen_off_timeout` alto em cada aparelho online, acorda via `KEYCODE_WAKEUP` apenas se `dumpsys power` acusar tela apagada e restaura os valores originais ao fechar. Na UI (`CampaignsTab.tsx`), uma função pura de ordenação coloca aparelhos `online` primeiro em ordem numérica natural com destaque verde.

**Tech Stack:** Rust (Tauri v2, Tokio, ADB CLI), React 19 + TypeScript (`CampaignsTab.tsx`).

**Spec:** `docs/superpowers/specs/2026-11-25-tela-sempre-ligada-e-online-destaque-design.md`

## Global Constraints
- Trabalhar exclusivamente no worktree isolado `quahog`, criando o branch `vicenzzopalma/tela-sempre-ligada` a partir de `atualizacoes-2026-11-04` (`f8840ba`).
- Nunca abrir ou matar o `esfera_v3.exe` aberto em produção, nunca rodar `npm run tauri build` nesta tarefa, nunca fazer `git push`.
- Nunca usar `input tap` ou `KEYCODE_BACK` no vigia de tela; nunca quebrar `whatsapp_link_guard` ou `segundo_voltar_so_com_a_busca_ainda_aberta`.
- Rodar testes Rust com `CARGO_TARGET_DIR=E:/cargo-target-quahog`, `-j 1`, `CARGO_INCREMENTAL=0`, `--config profile.dev.package.esfera_v3.debug=0` (com manifesto Common-Controls v6 ao lado do `.exe` de teste se ocorrer `0xc0000139`).

## Review Focus
- Celular só no Wi-Fi fora do carregador: `svc power stayon true` não basta; confirmar que `screen_off_timeout` alto + `KEYCODE_WAKEUP` condicional cobrem o modo bateria.
- Crash anterior deixou `screen_off_timeout` em `2147483647`: função `sanitize_original_timeout_ms` nunca persiste valor `>= 600_000` como original e restaura `60_000` ms.
- Tela já acesa durante digitação no WhatsApp: `is_screen_off_from_dumpsys` retorna `false` para `Awake`/`ON` e nenhum `KEYCODE_WAKEUP` desnecessário é disparado.
- Falha/desconexão ADB de um aparelho: erro isolado não interrompe o vigia dos outros aparelhos e permite reaplicação quando reconectar.
- Ordenação natural na UI: `"4"` aparece antes de `"10"` e `"12"`, todos antes de qualquer `"offline"`/`"degraded"`.

---

### Task 1: Lógica pura de `keep_screen_awake` e restauração em `src-tauri/src/adb_manager.rs`

**Files:**
- Modify: `src-tauri/src/adb_manager.rs`

**Interfaces:**
- Produces:
  - `pub const KEEP_AWAKE_TIMEOUT_MS: u64 = 2_147_483_647;`
  - `pub const KEEP_AWAKE_FALLBACK_TIMEOUT_MS: u64 = 1_800_000;`
  - `pub const DEFAULT_RESTORE_TIMEOUT_MS: u64 = 60_000;`
  - `pub fn sanitize_original_timeout_ms(raw: Option<&str>) -> u64`
  - `pub fn is_screen_off_from_dumpsys(output: &str) -> bool`
  - `pub fn keep_awake_enable_commands(timeout_ms: u64) -> Vec<Vec<String>>`
  - `pub fn keep_awake_restore_commands(original_timeout_ms: u64) -> Vec<Vec<String>>`
  - `pub async fn apply_keep_screen_awake(&self, serial: &str) -> Result<(), String>`
  - `pub async fn restore_screen_awake_all(&self)`
  - `pub fn start_screen_keep_awake(self: Arc<Self>)`

- [ ] **Step 1: Escrever testes unitários que falham primeiro (`screen_keep_awake_tests` em `adb_manager.rs`)**
  - `sanitize_original_timeout_preserva_valor_normal`: `"60000\n"` → `60_000`; `"30000"` → `30_000`; `"120000"` → `120_000`.
  - `sanitize_original_timeout_evita_salvar_valor_alto_de_crash`: `"2147483647"` → `60_000`; `"1800000"` → `60_000`; `"null"` / `None` / `"0"` → `60_000`.
  - `is_screen_off_detecta_apagada_e_preserva_acesa`: `"mWakefulness=Asleep"` → `true`; `"mWakefulness=Dozing"` → `true`; `"Display Power: state=OFF"` → `true`; `"mWakefulness=Awake\nDisplay Power: state=ON"` → `false`; saída vazia → `false` (fail-safe sem wakeup falso).
  - `keep_awake_commands_nunca_usam_tap_ou_back`: `keep_awake_enable_commands` inclui `svc power stayon true` e `settings put system screen_off_timeout`, sem `tap` nem `KEYCODE_BACK`; `keep_awake_restore_commands(60_000)` inclui `svc power stayon false` e `settings put system screen_off_timeout 60000`.

- [ ] **Step 2: Rodar os testes novos e confirmar falha (RED)**
  - Run: `cargo test --lib screen_keep_awake_tests`
  - Expected: FAIL (funções ainda não existem).

- [ ] **Step 3: Implementar `screen_keep_awake` em `src-tauri/src/adb_manager.rs`**
  - Guardar mapa `original_screen_timeouts: Arc<Mutex<HashMap<String, u64>>>` no `AdbManager` para lembrar o `screen_off_timeout` original de cada serial (só grava na 1ª vez que aplica na sessão, passando por `sanitize_original_timeout_ms`).
  - `apply_keep_screen_awake(&self, serial)`:
    1. Se o serial ainda não estiver em `original_screen_timeouts`, lê `settings get system screen_off_timeout` e guarda o valor sanitizado;
    2. Executa `svc power stayon true`;
    3. Executa `settings put system screen_off_timeout 2147483647` e verifica com `settings get system screen_off_timeout` (se não aceitou ou erro, aplica `1800000`);
    4. Consulta `dumpsys power` (ou `dumpsys display`): se `is_screen_off_from_dumpsys` for `true`, envia `input keyevent KEYCODE_WAKEUP` (e `wm dismiss-keyguard`).
  - `start_screen_keep_awake(self: Arc<Self>)`: laço Tokio a cada **45 s** (primeira execução após 5 s do boot) que lista os seriais `online` em `adb devices` (deduplicados, sem travar em erro de um aparelho) e chama `apply_keep_screen_awake`.
  - `restore_screen_awake_all(&self)`: percorre os seriais em `original_screen_timeouts` e envia `svc power stayon false` + `settings put system screen_off_timeout <orig>` com timeout curto (ex.: 2 s por aparelho) para não atrasar o fechamento do app.

- [ ] **Step 4: Rodar os testes e confirmar verde (GREEN)**
  - Run: `cargo test --lib screen_keep_awake_tests`
  - Expected: PASS (4/4).

- [ ] **Step 5: Commit**
  - `git commit -m "feat(adb): manter tela 100% ligada em USB e Wi-Fi enquanto Esfera aberto"`

---

### Task 2: Conectar `start_screen_keep_awake` no ciclo de vida do Tauri (`src-tauri/src/lib.rs`)

**Files:**
- Modify: `src-tauri/src/lib.rs`

**Interfaces:**
- Consumes: `AdbManager::start_screen_keep_awake`, `AdbManager::restore_screen_awake_all`

- [ ] **Step 1: Ligar `adb_manager.clone().start_screen_keep_awake()` logo junto ao `start_whatsapp_guard()` no `.setup(...)` de `src-tauri/src/lib.rs`**
- [ ] **Step 2: Garantir restauração limpa (`restore_screen_awake_all`) no encerramento do app (`RunEvent::ExitRequested` / `RunEvent::Exit`) sem bloquear indefinidamente (timeout global <= 4 s)**
- [ ] **Step 3: Verificar compilação e testes Rust (`cargo test --lib`)**
  - Expected: `cargo test --lib` 100% verde (0 failed).
- [ ] **Step 4: Commit**
  - `git commit -m "feat(app): iniciar vigia de tela ligada no boot e restaurar ao fechar"`

---

### Task 3: Ordenar e destacar celulares `online` no seletor da Régua Ao Vivo (`src/pages/CampaignsTab.tsx`)

**Files:**
- Modify: `src/pages/CampaignsTab.tsx` (e criar/atualizar helper puro testável se útil)

**Interfaces:**
- Produces: ordenação natural por status (`online` primeiro, depois `degraded`, depois `offline`) e por número natural (`4`, `10`, `12`), com bolinha verde e destaque visual claro para `online` na seção `Celulares autorizados` da Régua Ao Vivo.

- [ ] **Step 1: Implementar ordenação (`online` primeiro + ordem numérica natural) e destaque visual verde claro para os `online` (com separador/opacidade reduzida nos `offline`) na seção `Celulares autorizados` em `src/pages/CampaignsTab.tsx`**
- [ ] **Step 2: Validar com `npx tsc --noEmit` (exit 0) e testes completos `cargo test --lib` (0 failed)**
- [ ] **Step 3: Commit**
  - `git commit -m "feat(ui): destacar celulares online primeiro em ordem numerica na Regua Ao Vivo"`
