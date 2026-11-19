# Detector do WhatsApp do disparo (fase 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** o Esfera passa a saber, em cada envio, por qual WhatsApp do aparelho a mensagem saiu (pacote + usuário + número), capta as respostas de todos os WhatsApp do aparelho com essa mesma identidade e mostra quais respostas são de quem aquele mesmo WhatsApp disparou. Fase 1 não responde ninguém.

**Architecture:** o agente Android grava em cada linha de `/sdcard/esfera_optout.jsonl` o pacote, o usuário Android e, quando o WhatsApp expõe, o JID do próprio dono da conta. O Esfera grava `SourcePackage`/`SourceUser` em `ESF_ChipAttempt` no momento do envio, mantém `ESF_WaIdentity` (número de cada WhatsApp de cada aparelho, pela identidade do Esfera) e expõe `detected_replies` (resposta só conta se veio do mesmo aparelho+pacote+usuário que disparou para aquele número). A aba Aparelhos mostra as identidades e as respostas detectadas.

**Tech Stack:** Rust (Tauri, rusqlite), Kotlin (Android NotificationListenerService), React/TypeScript.

**Spec:** `D:\OBSIDIAN\projetos\pafixa-atendimento\resposta-disparo-celular-2026-11-18.md` (seções "Desenho v2" e "Decisões depois do revisor independente").

## Global Constraints
- Nunca usar IP como chave de aparelho: a âncora é `ESF_Device.EsferaDeviceId` (via `ESF_Device.rowid` no banco). Nunca renomear aparelho (`.agents/AGENTS.md`).
- Pacotes aceitos: os de `AdbManager::WHATSAPP_PACKAGES` (`com.whatsapp`, `com.whatsapp.w4b`).
- Número normalizado como em `ESF_ChipAttempt.SourceNumber`: `normalize_brazil_phone` (12 dígitos, sem o nono dígito, com 55).
- Fontes de `ESF_WaIdentity.Source`, em ordem de confiança: `notificacao` > `perfil` > `veritas` > `cadastro`. O cadastro manual (`ESF_Chip`) nunca sobrescreve fonte automática.
- Resposta detectada: mesmo `DeviceId` + `SourcePackage` + `SourceUser` do envio; `Outcome='enviado'`, `Purpose='campaign'`; recebida depois do envio e até 30 dias; campanha não excluída e com `ReturnNumber=''` (com `ReturnNumber` é do aviso antigo ao negociador); número em mais de uma campanha → a do envio mais recente.
- Tentativas antigas sem `SourcePackage` (antes desta versão) valem como `com.whatsapp`/0 só para o pacote `com.whatsapp`; nunca casam com resposta do Business.
- Testes Rust: `cd src-tauri && cargo test --lib <filtro>`; se sair 0xC0000139, recriar o manifesto do exe de teste (memória "Testes Rust no Windows").
- Sem `npm run tauri build` sem pedido explícito do dono; ao terminar, dizer "não compilado".
- Nada nesta fase envia mensagem a ninguém.

## Review Focus
1. Linha antiga do jsonl (sem `pkg`/`user`) chegando depois da troca do APK: tem de valer como `com.whatsapp`/0, sem erro (teste `linha_antiga_sem_pacote_vale_como_whatsapp_normal`, Tarefa 3).
2. Mesmo número disparado pelo WhatsApp normal e respondido no Business: não é detectado (teste `resposta_no_outro_whatsapp_nao_conta`, Tarefa 4).
3. Chip trocado: identidade nova do mesmo pacote/usuário com número diferente substitui a antiga e a resposta a um envio feito com o número antigo não conta (teste `troca_de_numero_invalida_resposta_ao_envio_antigo`, Tarefa 4).
4. Notificação de grupo e mensagem própria continuam fora (o filtro atual do ouvinte), também no Business (Tarefa 1, verificação manual no aparelho de teste).
5. Cadastro manual não derruba número detectado (teste `cadastro_nao_sobrescreve_notificacao`, Tarefa 2).

---

### Task 1: Agente Android lê todos os WhatsApp e grava pacote, usuário e dono da conta

**Files:**
- Modify: `src-agent/app/src/main/kotlin/com/esfera/agent/EsferaOptOutNotificationListener.kt:22-70`
- Modify: `src-agent/app/build.gradle.kts:15-16` (`versionCode = 4`, `versionName = "1.0.3"`)

**Interfaces:**
- Produces (linha JSON no `/sdcard/esfera_optout.jsonl`, campos novos opcionais): `{"title","text","ts","pkg":"com.whatsapp.w4b","user":0,"self":"5547999254497@s.whatsapp.net"|null,"kind":"text"|"media"}`. `self` = `Person.key` ou `Person.uri` de `EXTRA_MESSAGING_PERSON` quando contiver `@s.whatsapp.net` ou só dígitos (10 a 15); senão `null`. `kind="media"` quando o texto for marcador de mídia do WhatsApp (começa com 📷, 🎤, 🎥, 📄, 🎵 ou é "Foto", "Áudio", "Vídeo", "Documento", "Figurinha", "Mensagem de voz").

- [ ] **Step 1:** aceitar `sbn.packageName` em `setOf("com.whatsapp","com.whatsapp.w4b")`; demais filtros iguais.
- [ ] **Step 2:** passar `pkg = sbn.packageName`, `user = sbn.user.hashCode()` (identificador do `UserHandle`), `self` e `kind` para `recordIfOptOut` e gravar no JSON; a chave de deduplicação inclui `pkg` e `user`.
- [ ] **Step 3:** subir `versionCode`/`versionName`.
- [ ] **Step 4:** compilar: `powershell -File build-agent.ps1` (ou `src-agent\gradlew.bat assembleRelease` com o SDK de `src-agent/local.properties`). Expected: `Esfera_Agent_ADB.apk` novo em `src-tauri/binaries` com versionCode 4 (`aapt dump badging` ou `verify_apk.bat`).
- [ ] **Step 5:** instalar só no aparelho de teste (Moto G22, identidade ESF-00829256, achar o endereço atual pelo `adb devices -l` + `getprop ro.serialno` = 0082925603) com `adb install -r`, conferir `enabled_notification_listeners` e ler `cat /sdcard/esfera_optout.jsonl` depois de uma notificação real: a linha tem `pkg`, `user`, `kind`, e `self` preenchido ou `null`. Registrar no relatório se `self` veio (decide a fonte `notificacao`).

### Task 2: Banco: identidade de cada WhatsApp e origem do envio

**Files:**
- Modify: `src-tauri/src/db.rs` (migrações perto de `:1017-1033`; `reserve_attempt` `:2939-2970`; `remember_reply` `:2887-2890`)
- Test: `src-tauri/src/db.rs` (módulo de testes, helper `temp_db`)

**Interfaces:**
- Produces:
  - Colunas: `ESF_ChipAttempt.SourcePackage TEXT NOT NULL DEFAULT ''`, `ESF_ChipAttempt.SourceUser INTEGER NOT NULL DEFAULT 0`; `ESF_ReplyInbound.Package TEXT NOT NULL DEFAULT ''`, `ESF_ReplyInbound.User INTEGER NOT NULL DEFAULT 0`, `ESF_ReplyInbound.Kind TEXT NOT NULL DEFAULT 'text'`.
  - Tabela `ESF_WaIdentity(DeviceId INTEGER NOT NULL, Package TEXT NOT NULL, User INTEGER NOT NULL, Phone TEXT NOT NULL, Source TEXT NOT NULL, SeenAt TEXT NOT NULL DEFAULT (datetime('now')), PRIMARY KEY(DeviceId, Package, User))` + histórico `ESF_WaIdentityHistory(DeviceId, Package, User, Phone, Source, From TEXT, Until TEXT)`.
  - `pub fn record_wa_identity(&self, device_id: i32, package: &str, user: u32, phone: &str, source: &str) -> Result<bool, String>` (true = mudou; fonte menos confiável nunca troca número de fonte mais confiável; número diferente da mesma fonte ou de fonte mais confiável troca e fecha o período anterior no histórico).
  - `pub fn wa_identity(&self, device_id: i32, package: &str, user: u32) -> Option<(String, String)>` (número, fonte).
  - `pub fn set_attempt_source(&self, attempt_id: i64, package: &str, user: u32) -> Result<(), String>`: grava pacote/usuário e, se houver identidade automática, troca `SourceNumber` pelo número dela.
  - `pub fn remember_reply_from(&self, event_id: &str, company: i32, serial: &str, phone: &str, received_at: &str, text: &str, package: &str, user: u32, kind: &str) -> Result<(), String>`; `remember_reply` passa a chamar esta com `com.whatsapp`, 0, `text`.

- [ ] **Step 1: testes** `identidade_nova_grava_e_troca_de_numero_fecha_periodo`, `cadastro_nao_sobrescreve_notificacao` (record `notificacao` 554799254497, depois `cadastro` 554799200366 → continua 554799254497, retorna false), `envio_grava_pacote_usuario_e_numero_detectado` (reserve + `set_attempt_source("com.whatsapp.w4b",0)` com identidade `notificacao` → `SourcePackage='com.whatsapp.w4b'`, `SourceNumber='554799254497'`), `resposta_guarda_pacote_usuario_e_tipo`.
- [ ] **Step 2:** `cargo test --lib identidade_ cadastro_nao envio_grava resposta_guarda` → falham (funções não existem).
- [ ] **Step 3:** implementar migrações e funções.
- [ ] **Step 4:** mesmos testes passam; `cargo test --lib db::` inteiro verde.

### Task 3: Envio grava o WhatsApp usado; importação lê os campos novos

**Files:**
- Modify: `src-tauri/src/adb_manager.rs:4799-4823` (`send_whatsapp_parts` devolve o alvo usado)
- Modify: `src-tauri/src/dispatcher.rs:1745-1790`, `:2001-2015`, `:2270-2290` (os três chamadores), `:345-370` (`process_opt_out_jsonl`)

**Interfaces:**
- Consumes: Task 2 (`set_attempt_source`, `remember_reply_from`, `record_wa_identity`).
- Produces: `pub fn last_send_target(serial: &str) -> Option<(&'static str, u32)>` em `AdbManager` (o `(pkg, user)` que o último `send_whatsapp_parts` daquele aparelho usou, guardado num `LazyLock<Mutex<HashMap>>` no começo do envio, antes de tocar na tela). Os chamadores, logo depois de `send_whatsapp_parts` (sucesso ou falha), chamam `db.set_attempt_source(attempt, pkg, user)`.
- `process_opt_out_jsonl`: lê `pkg` (padrão `com.whatsapp`), `user` (padrão 0), `kind` (padrão `text`), `self`; chama `remember_reply_from`; se `self` tiver dígitos válidos, `record_wa_identity(device_rowid, pkg, user, normalize_brazil_phone(self), "notificacao")`. O `EventId` continua o hash da linha (linha antiga = mesmo id de antes).

- [ ] **Step 1: testes** `linha_antiga_sem_pacote_vale_como_whatsapp_normal`, `linha_nova_do_business_guarda_pacote_e_identidade` (processa uma linha com `pkg=com.whatsapp.w4b`, `self=5547999254497@s.whatsapp.net` → `ESF_ReplyInbound.Package='com.whatsapp.w4b'` e `wa_identity(…,"com.whatsapp.w4b",0)` = 554799254497/notificacao).
- [ ] **Step 2:** rodar → falham.
- [ ] **Step 3:** implementar `last_send_target`, gravação nos três chamadores, leitura dos campos novos.
- [ ] **Step 4:** testes passam; `cargo test --lib dispatcher:: adb_manager::` verde.

### Task 4: Detector de respostas do mesmo WhatsApp

**Files:**
- Modify: `src-tauri/src/db.rs` (função nova perto de `return_replies` `:6779`)
- Modify: `src-tauri/src/commands.rs` (comando novo) e `src-tauri/src/lib.rs:167` (registrar no `generate_handler!`)

**Interfaces:**
- Produces:
  - `pub struct DetectedReply { pub event_id: String, pub device_id: i32, pub device_name: String, pub package: String, pub user: u32, pub source_number: String, pub source_kind: String, pub campaign_id: i32, pub campaign_name: String, pub phone: String, pub document: String, pub sent_at: String, pub received_at: String, pub text: String, pub kind: String }` (`Serialize`).
  - `pub fn detected_replies(&self, since: &str) -> Result<Vec<DetectedReply>, String>`: regra das Global Constraints; `source_number`/`source_kind` = identidade vigente no `sent_at` (histórico); se a identidade do pacote/usuário mudou de número depois do envio, a resposta não entra.
  - `#[tauri::command] pub fn get_detected_replies(state, days: Option<u32>) -> Result<Vec<DetectedReply>, String>` (padrão 7 dias) e `#[tauri::command] pub fn get_wa_identities(state) -> Result<Vec<WaIdentityRow>, String>` (`WaIdentityRow { device_id, device_name, esfera_device_id, package, user, phone, source, seen_at }`).
- [ ] **Step 1: testes** `resposta_do_mesmo_whatsapp_e_detectada`, `resposta_no_outro_whatsapp_nao_conta`, `resposta_antes_do_envio_ou_apos_30_dias_nao_conta`, `campanha_com_return_number_fica_fora`, `numero_em_duas_campanhas_fica_com_a_mais_recente`, `troca_de_numero_invalida_resposta_ao_envio_antigo`, `envio_antigo_sem_pacote_so_casa_com_whatsapp_normal`.
- [ ] **Step 2:** rodar → falham.
- [ ] **Step 3:** implementar consulta, comandos e registro.
- [ ] **Step 4:** testes passam; `cargo test --lib` inteiro verde (anotar a contagem).

### Task 5: Aba Aparelhos mostra identidades e respostas detectadas

**Files:**
- Modify: `src/pages/DevicesTab.tsx` (seção nova no fim, sem mudar o que existe)
- Modify: `src/tauri.ts` (wrappers `getDetectedReplies(days)` e `getWaIdentities()` tipados)

**Interfaces:**
- Consumes: Task 4 (`get_detected_replies`, `get_wa_identities`, campos em snake_case).
- Produces: seção "WhatsApp de cada aparelho" (tabela: aparelho, WhatsApp normal/Business/clone uN, número, fonte, visto em; fonte `cadastro` com aviso "não detectado") e "Respostas detectadas (7 dias)" (aparelho, WhatsApp, campanha, número do devedor mascarado no meio, recebida, texto ou "📎 mídia"). Atualiza a cada 30 s. Nunca permite editar nome de aparelho.
- [ ] **Step 1:** wrappers em `tauri.ts`.
- [ ] **Step 2:** seção nova em `DevicesTab.tsx` no padrão visual da aba.
- [ ] **Step 3:** `npx tsc --noEmit` sem erro novo.

### Task 6: Fechamento

- [ ] **Step 1:** suíte Rust inteira verde; `npx tsc --noEmit`; APK novo verificado (Task 1 Step 5).
- [ ] **Step 2:** commit no branch `atualizacoes-2026-11-04` (só os arquivos desta fase) com a mensagem "feat(esfera-v3): detector do WhatsApp do disparo (fase 1)" e a atribuição.
- [ ] **Step 3:** atualizar a nota do cofre com o estado e dizer ao dono "não compilado"; a troca do `.exe` (com `npm run tauri build`) e do APK nos aparelhos fica para quando ele pedir, com o disparo pausado.
