# Régua Ao Vivo 15d/30d da Carteira da Marcela + Integração (Fase 3 — Esfera v3) Implementation Plan

> **Substituído em 17/12/2026 (ordem do dono):** o Esfera não grava mais nada no Konfiansa e não usa mais a ponte (`KonfiansaBridge`). A leitura é só por `SELECT` com o usuário `Konfiansa_BI` (`src-tauri/src/konfiansa_sql.rs`) e o histórico é registrado por uma pessoa. O que este documento diz sobre ponte, sessão e gravação de histórico não vale mais.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Integrar Fase 1 + Fase 2B sobre `atualizacoes-2026-11-04` e implementar no Esfera v3 o motor contínuo **Régua Ao Vivo (15d e 30d)** da carteira da Marcela (Tecnoponto, credor `598`) com envio em bolha única preservando quebras de linha, consulta ao Konfiansa, travas fail-closed via VPS, variação leve por IA com bloco jurídico travado, histórico Konfiansa `63`/`100` interno+externo, modo Dry-run e painel de controle/aprovação na aba Campanhas.

**Architecture:** Um novo módulo `src-tauri/src/live_cadence.rs` concentra as regras puras de elegibilidade (idade real do título no Konfiansa, `30+` pula `15d`, `AcordosVivos` excluindo só parcelamentos vivos e boletos/PIX no prazo, `[TITULOS]` com todos os vencidos em aberto, dedup `(CodProcesso, Estagio, AssinaturaTitulos)`, máximo 1 processo/CNPJ a cada 7 dias, variação leve por IA com bloco jurídico 100% travado e checagem pós-IA, e fail-closed para Konfiansa/VPS). `adb_manager.rs` ganha entrega em bolha única preservando `\n`/`\n\n`; `konfiansa_history.rs` ganha gravação imediata tipo `63`/`100` interno+externo (`ENVIO REALESS`); `db.rs` persiste configuração/fila/log da régua e refina `return_replies` para mesmo credor; `commands.rs` e `CampaignsTab.tsx` expõem o painel com acesso restrito a `master` e `gestor`.

**Tech Stack:** Rust (Tauri v2, rusqlite, reqwest, tokio, serde_json), SQL Server via `KonfiansaBridge.exe`, React + TypeScript (`src/pages/CampaignsTab.tsx`).

**Spec:** `D:\Novo\Esfera v3\docs\superpowers\specs\2026-11-24-regua-ao-vivo-tecnoponto-design.md` (Módulos 1, 2, 4 e Fase 3)

## Global Constraints

- Fluxo HCI obrigatório no WhatsApp (nunca `wa.me`, `api.whatsapp.com`, `ACTION_VIEW`).
- Nunca mencionar taxa de emissão de boleto ou PIX.
- Sem `SAIR` em `15d` e `30d` (decisão do dono).
- Histórico no Konfiansa gravado como **interno + externo** (`HisExterno = 0` e `1`), tipo **`63`** (em situações `{1, 3, 9, 25, 48}`) ou **`100`** (fora delas), **NUNCA `41`**, padrão `'ENVIO REALESS'` sem `"robô"` nem `"IA"`.
- `optout`/`SAIR` ou `sem_whatsapp` descarta apenas aquele telefone e tenta o próximo celular qualificado; `conversa_ativa` (7 dias), `aguardando_humano` e `arquivada` bloqueiam o **CNPJ inteiro**.
- `Enabled = false`, `DryRun = true` e `Mode30d = "confirm"` (`Confirmar lote`) por padrão inicial seguro.
- Zero PII e zero segredos em código, testes, logs ou commits; número exclusivo de teste `75988052539`.
- **NÃO** rodar `npm run tauri build`, **NÃO** abrir `esfera_v3.exe`, **NÃO** enviar mensagens a clientes e **NÃO** tocar no working tree principal `D:\Novo\Esfera v3`.
- Testes Rust no Windows: usar `CARGO_INCREMENTAL=0`, `-j 1`, `--config profile.dev.package.esfera_v3.debug=0`, `CARGO_TARGET_DIR=E:/cargo-target-quahog` e manifesto Common-Controls v6 ao lado do exe de teste se ocorrer `0xc0000139`.

## Review Focus

- IA tentando alterar 1 caractere do bloco jurídico de `30d` (`Prezado(a) [EMPRESA] - [CNPJ]`, `Processo: [PROCESSO]`, lista `[TITULOS]`, `SPC/Serasa`, `protesto em cartório`, `48h`) ou inserindo texto sobre taxa de emissão -> validação determinística pós-IA rejeita e aplica fallback seguro pré-aprovado preservando o bloco exato -> testado na **Task 3**.
- Processo com PIX à vista **vencido e não pago** (`QtdParcelas = 1`, `DtaVencimento < hoje`, `DtaRecebido IS NULL`) **entra** na régua, enquanto parcelamento vivo (`QtdParcelas > 1`) ou PIX/boleto ainda no prazo (`DtaVencimento >= hoje`) **bloqueia** -> testado na **Task 3**.
- Telefone 1 com `optout` na VPS + Telefone 2 limpo do mesmo CNPJ -> seleciona Telefone 2 (não bloqueia CNPJ); mas Telefone 1 com `arquivada` ou `conversa_ativa` -> bloqueia o CNPJ inteiro; em `Confirmar lote`, troca de telefone após `sem_whatsapp` exige nova aprovação -> testado nas **Tasks 3 e 4**.
- Envio em bolha única (`single_bubble_part`) preserva integralmente `\n` e `\n\n` da carta de `30d` e das linhas de `[TITULOS]`, conta como `1` parte no teto da rede e não altera o `split_human_parts` das campanhas manuais -> testado na **Task 2**.
- Fail-closed: erro/timeout do `KonfiansaBridge` ou da rota `/api/desktop/regua/supressoes` da VPS pausa o ciclo com registro em `ESF_LiveCadenceLog` e zero disparos; `colaborador` recebe erro de permissão ao tentar ligar `Ao vivo`, editar templates ou aprovar lote `30d` -> testado na **Task 4**.

---

## File Structure

- Modify (integração base): `src-tauri/src/{body_vars.rs, lib.rs, db.rs, commands.rs, dispatcher.rs}`, `src/pages/CampaignsTab.tsx`, `src/types.ts` (trazendo Fase 1 sobre `vicenzzopalma/fase2b-hub-regua-supressoes`).
- Modify: `src-tauri/src/adb_manager.rs` — helper `single_bubble_part` e digitação segura de `\n` sem acionar Enter=Enviar.
- Modify: `src-tauri/src/konfiansa_history.rs` — `record_cadence_history` imediato tipo `63`/`100` interno+externo (`ENVIO REALESS`).
- Modify: `src-tauri/src/db.rs` — tabelas `ESF_LiveCadenceConfig`, `ESF_LiveCadenceItem`, `ESF_LiveCadenceLog`, refinamento de `return_replies` para mesmo credor (`KonfiansaCredor > 0`), e opt-out global `is_opted_out_any_company`.
- Create: `src-tauri/src/live_cadence.rs` — motor de elegibilidade, query Konfiansa (validando schema real somente leitura se acessível), cliente HTTP fail-closed para `/api/desktop/regua/supressoes`, montagem + validação pós-IA do bloco jurídico, e loop de execução/Dry-run.
- Modify: `src-tauri/src/commands.rs` e `src-tauri/src/lib.rs` — comandos Tauri da Régua Ao Vivo (`master`/`gestor`) + suporte opcional de credor Konfiansa em campanhas manuais.
- Modify: `src/pages/CampaignsTab.tsx` — sub-aba/painel **Régua Ao Vivo (Tecnoponto — Carteira Marcela)** com Dry-run, Confirmar lote / Automático, selos de variáveis e breakdown de bloqueios.

---

### Task 1: Branch integrado Fase 1 + Fase 2B sobre `atualizacoes-2026-11-04`

**Files:**
- Branch: criar `vicenzzopalma/regua-ao-vivo-fase3` a partir de `vicenzzopalma/fase2b-hub-regua-supressoes` (`8586c81`, sobre `atualizacoes-2026-11-04` @ `f364fc5`) no worktree `quahog`.
- Integrar os 5 commits da Fase 1 (`ede5319..d5c9974` de `vicenzzopalma/feat-fase-1-identificador`), conciliando `ESF_Contact` (`Document` + `ExtraFieldsJson`) e `import_campaign_contacts`.

**Interfaces:**
- Produces: branch unificado contendo Fase 1 (`body_vars.rs`, `ExtraFieldsJson`, `blocked_missing_var`, `inspect_campaign_variables`, `finalize_contact_message`, UI selos) + Fase 2B (`hub-standalone` `/api/desktop/regua/supressoes`) + código real de `atualizacoes-2026-11-04` (`konfiansa_bridge.cs`, `konfiansa_history.rs`, `hub_client.rs`, `retorno_negociador.rs`).

- [ ] **Step 1: Criar o branch integrado e aplicar os 5 commits da Fase 1**

Resolver eventuais conflitos em `db.rs`, `commands.rs`, `dispatcher.rs` e `CampaignsTab.tsx` preservando **tanto** `Document` quanto `ExtraFieldsJson` em `ESF_Contact` e em `import_campaign_contacts`.

- [ ] **Step 2: Validar compilação e testes antes de iniciar código novo**

Run (em `src-tauri`): `cargo test --lib -j 1 --config profile.dev.package.esfera_v3.debug=0` (com `CARGO_INCREMENTAL=0` e `CARGO_TARGET_DIR=E:/cargo-target-quahog`)
Run (raiz): `npx tsc --noEmit`
Expected: PASS (0 failed) e `tsc` exit 0.

- [ ] **Step 3: Commit da integração limpa (se houve merge/ajustes)**

```bash
git commit -m "chore(esfera): integrate Phase 1 body_vars onto atualizacoes-2026-11-04 + Phase 2B"
```

---

### Task 2: Bolha única com quebras de linha (`adb_manager.rs`), histórico `63`/`100` (`konfiansa_history.rs`) e retornos multicampanha (`db.rs`)

**Files:**
- Modify: `src-tauri/src/adb_manager.rs`
- Modify: `src-tauri/src/konfiansa_history.rs`
- Modify: `src-tauri/src/db.rs:7345-7395` + helper `is_opted_out_any_company`

**Interfaces:**
- Produces:
  - `AdbManager::single_bubble_part(message: &str) -> Vec<String>` (normaliza `\r\n` -> `\n`, preserva `\n` e `\n\n` dentro de 1 única string) e suporte em `wa_fill_and_send` / `send_whatsapp_parts` para enviar quebras de linha sem acionar Enter=Enviar.
  - `konfiansa_history::cadence_history_type(situacao: i32) -> i32` (`63` para `{1, 3, 9, 25, 48}`, `100` para demais; nunca `41`)
  - `konfiansa_history::build_cadence_history_texts(stage: &str, phone: &str, titulos: &[String]) -> (String, String)` (interno e externo `'ENVIO REALESS'`, sem emoji, sem `"robô"`/`"IA"`)
  - `konfiansa_history::record_cadence_history(processo: i64, situacao: i32, stage: &str, phone: &str, titulos: &[String], usuario: &str) -> Result<String, String>`
  - `Database::is_opted_out_any_company(&self, phone: &str) -> bool`
  - `Database::return_replies` aceitando múltiplos envios quando pertencem ao mesmo `KonfiansaCredor > 0` (roteando pelo envio mais recente) e preservando descarte quando credores forem diferentes/desconhecidos.

- [ ] **Step 1: Escrever testes unitários falhando em `adb_manager.rs`, `konfiansa_history.rs` e `db.rs`**

Cobrir: `single_bubble_part` preservando 8 parágrafos + lista `[TITULOS]` em 1 parte; `cadence_history_type` devolvendo `63` para `{1,3,9,25,48}` e `100` para `5`/`12`/`36` (nunca `41`); `build_cadence_history_texts` sem `"robô"`/`"IA"` e sem emoji; `return_replies` roteando para o envio mais recente quando `15d` e `30d` (ou campanha Tecnoponto `598`) coexistem no mesmo credor `598`, e mantendo descarte quando há 2 campanhas de credores distintos; `is_opted_out_any_company` encontrando opt-out de outra empresa.

- [ ] **Step 2: Implementar as alterações em `adb_manager.rs`, `konfiansa_history.rs` e `db.rs`**

- [ ] **Step 3: Rodar os testes específicos até passar e commitar**

Run: `cargo test --lib -j 1 --config profile.dev.package.esfera_v3.debug=0 single_bubble` e `cadence_history` e `return_replies`
Expected: PASS (0 failed).

```bash
git add src-tauri/src/adb_manager.rs src-tauri/src/konfiansa_history.rs src-tauri/src/db.rs
git commit -m "feat(esfera): add single-bubble newlines, cadence history 63/100 and same-creditor returns"
```

---

### Task 3: Motor puro da Régua Ao Vivo, Query Konfiansa e Cliente VPS Fail-Closed (`live_cadence.rs`)

**Files:**
- Create: `src-tauri/src/live_cadence.rs`
- Modify: `src-tauri/src/lib.rs` (`pub mod live_cadence;`)

**Interfaces:**
- Consumes: `crate::body_vars`, `crate::konfiansa_history`, `crate::hub_client::client_vps`
- Produces:
  - `pub const DEFAULT_TEMPLATE_15D: &str` e `pub const DEFAULT_TEMPLATE_30D: &str` (exatos do spec, sem `SAIR`)
  - `pub struct KonfiansaTitle`, `pub struct KonfiansaProcessCandidate`, `pub struct VpsSuppressionResult`, `pub struct CadenceDecision`
  - `pub fn evaluate_candidates(candidates: &[KonfiansaProcessCandidate], today: NaiveDate, vps: &HashMap<String, VpsSuppressionResult>, local_optouts: &HashSet<String>, sent_signatures: &HashSet<(i64, String, String)>, recent_cnpj_sends: &HashMap<String, NaiveDate>) -> Vec<CadenceDecision>`
  - `pub fn build_locked_30d_message(template: &str, empresa: &str, cnpj: &str, processo: i64, titulos_lines: &[String], ai_opening: Option<&str>, ai_closing: Option<&str>) -> Result<String, String>`
  - `pub fn verify_30d_invariants(final_text: &str, empresa: &str, cnpj: &str, processo: i64, titulos_lines: &[String]) -> Result<(), String>`
  - `pub fn query_marcela_portfolio_sql(...) -> String` (validando schema real via `KonfiansaBridge.exe` em modo somente leitura se disponível na máquina, registrando `CodCobrador` da Marcela e coluna da espécie `DP Q.C`!)
  - `pub async fn fetch_vps_suppressions(hub_url: &str, hub_token: &str, janela_dias: u32, itens: &[(String, Vec<String>)]) -> Result<HashMap<String, VpsSuppressionResult>, String>` (fail-closed: qualquer status != 200 ou `ok != true` retorna `Err`)

- [ ] **Step 1: Conferência somente leitura do schema SQL Server (se Konfiansa acessível) e escrita dos testes falhando em `live_cadence.rs`**

Testes obrigatórios:
1. Estágio `15d` (15–29 dias) vs `30d` (30+ dias pula `15d`); processo < 15 dias ignorado.
2. Situações aceitas `{1, 3, 9, 25, 48}`; situações `2`/`5`/`12`/`36`/`46` bloqueadas.
3. PIX à vista vencido sem pagamento (`QtdParcelas = 1`, vencido, não pago) **não** bloqueia; parcelamento vivo (`QtdParcelas > 1`) e boleto/PIX no prazo **bloqueiam**.
4. `[TITULOS]` em `30d` inclui todos os vencidos em aberto (`>= 1` dia), excluindo pagos/`JaQuitadoEmOutro`; `AssinaturaTitulos` impede reenvio duplicado mas habilita `30d` após `15d` ou novo título vencido.
5. Múltiplos processos no mesmo CNPJ -> prioriza 1 (`30d` antes de `15d`, mais antigo), respeitando intervalo de 7 dias.
6. Supressão diferenciada: `conversa_ativa` ou `arquivada` em 1 telefone bloqueia o CNPJ inteiro; `optout` em 1 telefone descarta só aquele telefone e escolhe o próximo celular qualificado.
7. `build_locked_30d_message` + `verify_30d_invariants`: rejeita saída de IA que altere 1 dígito do CNPJ/processo/títulos/`48h` ou mencione taxa de emissão, caindo no fallback determinístico; rejeita se restar qualquer marcador `[...]`/`{...}` (`find_unresolved_markers`).

- [ ] **Step 2: Implementar `src-tauri/src/live_cadence.rs` e registrar em `lib.rs`**

- [ ] **Step 3: Rodar os testes de `live_cadence` até passar e commitar**

Run: `cargo test --lib -j 1 --config profile.dev.package.esfera_v3.debug=0 live_cadence`
Expected: PASS (0 failed).

```bash
git add src-tauri/src/live_cadence.rs src-tauri/src/lib.rs
git commit -m "feat(esfera): implement live_cadence eligibility engine, locked 30d guard and VPS client"
```

---

### Task 4: Persistência SQLite, agendador Ao Vivo, comandos Tauri e Konfiansa opcional em campanhas manuais (`db.rs`, `commands.rs`, `live_cadence.rs`, `lib.rs`)

**Files:**
- Modify: `src-tauri/src/db.rs` (tabelas `ESF_LiveCadenceConfig`, `ESF_LiveCadenceItem`, `ESF_LiveCadenceLog` + CRUD + garantia de campanha de sistema `KonfiansaCredor = 598`, `ReturnNumber = "*"`)
- Modify: `src-tauri/src/live_cadence.rs` (agendador `start_worker` respeitando `Enabled`, `DryRun`, `within_send_window()`, `device_operation_lock`, revalidação just-in-time Konfiansa + VPS, envio em bolha única, `sem_whatsapp` fallback com reaprovação em `Confirmar lote`, e gravação de histórico `63`/`100`)
- Modify: `src-tauri/src/commands.rs` e `src-tauri/src/lib.rs` (comandos `get_live_cadence_state`, `save_live_cadence_config`, `run_live_cadence_scan_now`, `approve_live_cadence_30d_items`, `skip_live_cadence_item`, controle `master`/`gestor`, e `konfiansa_credor` opcional em `create_campaign`/`update_campaign`/`inspect_campaign_variables`)

**Interfaces:**
- Produces: comandos IPC completos para a UI da Régua Ao Vivo e ciclo de background seguro (desligado por padrão, `DryRun = true`, `Mode30d = "confirm"`).

- [ ] **Step 1: Escrever testes de banco, permissão (`colaborador` bloqueado vs `master`/`gestor` permitido), fluxo `DryRun`, fluxo `Confirmar lote` (inclusive reaprovação em troca de telefone após `sem_whatsapp`) e fail-closed**

- [ ] **Step 2: Implementar tabelas, agendador e comandos Tauri (registrando todos em `lib.rs`)**

- [ ] **Step 3: Rodar os testes de `db`, `commands` e `live_cadence` até passar e commitar**

Run: `cargo test --lib -j 1 --config profile.dev.package.esfera_v3.debug=0`
Expected: PASS (0 failed).

```bash
git add src-tauri/src/db.rs src-tauri/src/live_cadence.rs src-tauri/src/commands.rs src-tauri/src/lib.rs
git commit -m "feat(esfera): add live cadence persistence, scheduler, Tauri commands and RBAC"
```

---

### Task 5: Painel "Régua Ao Vivo (Tecnoponto)" na UI (`src/pages/CampaignsTab.tsx` + `src/types.ts`)

**Files:**
- Modify: `src/types.ts` (tipos `LiveCadenceConfig`, `LiveCadenceItem`, `LiveCadenceState`)
- Modify: `src/pages/CampaignsTab.tsx` (sub-aba/painel **Régua Ao Vivo (Tecnoponto — Carteira Marcela)**)

**Interfaces:**
- Consumes: `get_live_cadence_state`, `save_live_cadence_config`, `run_live_cadence_scan_now`, `approve_live_cadence_30d_items`, `skip_live_cadence_item`
- Produces: tela funcional com interruptor `Ao vivo`, interruptor `Simulação (Dry-run)`, seletor de celulares, seletor `Confirmar lote` / `Automático` para `30+ dias`, lista revisável de `30d` com prévia completa do texto e botões `Aprovar selecionados` / `Pular`, editor dos 2 templates com selos do Identificador de Corpo (`Konfiansa`), contadores ao vivo e tabela de bloqueios por motivo, com controles de edição/ação bloqueados para `colaborador`.

- [ ] **Step 1: Adicionar tipos em `src/types.ts` e implementar o painel em `src/pages/CampaignsTab.tsx`**

- [ ] **Step 2: Verificação completa em isolamento (zero build release)**

Run (raiz): `npx tsc --noEmit`
Run (em `src-tauri`): `cargo test --lib -j 1 --config profile.dev.package.esfera_v3.debug=0` (com `CARGO_INCREMENTAL=0`, `CARGO_TARGET_DIR=E:/cargo-target-quahog`)
Run (em `hub-standalone`): `cargo test -j 1` (com `CARGO_INCREMENTAL=0`, `CARGO_TARGET_DIR=E:/cargo-target-hub`)
Expected: `npx tsc --noEmit` exit 0; `src-tauri` 0 failed; `hub-standalone` 0 failed.

- [ ] **Step 3: Commit**

```bash
git add src/types.ts src/pages/CampaignsTab.tsx
git commit -m "feat(esfera): add Live Cadence 15d/30d Tecnoponto panel in CampaignsTab"
```

---

## Self-Review

- **Spec coverage:** cobre 100% da Fase 3 + integração da Fase 1 + Fase 2B + todas as 4 escolhas finais do dono e as 6 decisões técnicas do Builder Check (bolha única `\n`, histórico `63`/`100` interno+externo, `AcordosVivos` refinado, `SAIR` descartando só telefone, sem `SAIR` em `15d`/`30d`, `Confirmar lote` padrão, RBAC `master`/`gestor`, Dry-run, fail-closed).
- **Segurança:** inicia desligado (`Enabled=false`, `DryRun=true`, `Mode30d="confirm"`), zero deploy, zero build de release, zero PII.
