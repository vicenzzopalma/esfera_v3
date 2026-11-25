# Identificador e Trava Universal de Corpo (Fase 1 — Esfera v3) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Impedir estruturalmente que qualquer campanha no Esfera v3 envie marcadores de variável não preenchidos (`[...]`, `{...}`, `{{...}}`, `<...>`), com detecção em tempo real, mapeamento de colunas da planilha (`ExtraFieldsJson`) e portão final fail-closed por contato antes do disparo HCI.

**Architecture:** Um módulo puro `src-tauri/src/body_vars.rs` concentra gramática de extração, normalização de chaves (case/acentos), classificação de origem (`ContactName`, `SheetColumn`, `Konfiansa`, `Unknown`), renderização por contato e detecção residual pós-IA. `db.rs` persiste colunas extras da planilha em `ESF_Contact.ExtraFieldsJson`, `commands.rs` e `CampaignsTab.tsx` bloqueiam na criação/início quando há marcador sem origem, e `dispatcher.rs` executa a barreira final por contato antes de reservar chip ou digitar no WhatsApp.

**Tech Stack:** Rust (Tauri v2, rusqlite, serde_json), React + TypeScript (`src/pages/CampaignsTab.tsx`).

**Spec:** `docs/superpowers/specs/2026-11-24-regua-ao-vivo-tecnoponto-design.md` (Módulo 1 e Fase 1)

## Global Constraints

- Envio no WhatsApp estritamente via fluxo HCI sem links (`wa.me`, `api.whatsapp.com`, `ACTION_VIEW` proibidos).
- Nunca mencionar taxa de emissão de boleto ou PIX.
- Campanhas manuais continuam exigindo 3 partes (saudação, mensagem, encerramento), proibição de links e valores financeiros, e `SAIR` em todas as variações do encerramento (`commands.rs:4248-4279`).
- Parênteses normais da língua portuguesa (`Prezado(a)`, `(SPC/Serasa)`) nunca podem ser tratados como marcador de variável.
- Zero PII e zero segredos em código, testes, logs ou commits.
- Não executar `npm run tauri build` e não alterar o working tree principal `D:\Novo\Esfera v3`; testar em worktree isolado com `CARGO_INCREMENTAL=0`, `-j 2` e `--config profile.dev.package.esfera_v3.debug=0` (com manifesto Common-Controls v6 ao lado do exe de teste se ocorrer `0xc0000139`).

## Review Focus

- Parênteses legítimos (`Prezado(a)`, `(SPC/Serasa)`, `(11)`) vs. marcadores não resolvidos (`[EMPRESA]`, `[DATA CONVIDADA]`, `{PROCESSO}`, `{{CNPJ}}`, `<TITULO>`) -> coberto por testes na **Task 1**.
- Convivência de blocos spintax (`{Oi|Olá}` com `use_spintax=true`) e marcadores `[COLUNA]` / `{COLUNA}` sem falso positivo nem substituição indevida -> coberto por testes nas **Tasks 1 e 3**.
- Cabeçalho de planilha com acentuação/caixa diferente (`"Razão Social"` casando `[RAZAO SOCIAL]`) e linha individual com célula vazia -> bloqueia somente aquele contato como `blocked_missing_var` sem consumir cota de chip -> coberto por testes nas **Tasks 2 e 4**.
- Variação por IA reintroduzindo marcador cru (`[COLUNA]`, `{nome}`, `<DATA>`) ou substituição da planilha inserindo link -> barreira final pré-envio no `dispatcher.rs` rejeita antes de `reserve_chip_attempt` e `send_whatsapp_parts` -> coberto por testes na **Task 4**.
- Retrocompatibilidade com bancos existentes (`ALTER TABLE ESF_Contact ADD COLUMN ExtraFieldsJson TEXT DEFAULT '{}'`), contatos antigos com `ExtraFieldsJson` vazio/`NULL` e importação em modo `"add"` preservando `extraFields` existentes -> coberto por testes nas **Tasks 2 e 5**.

---

## File Structure

- Create: `src-tauri/src/body_vars.rs` — parser de marcadores, normalização de nomes, classificação por origem, renderização e detecção residual.
- Modify: `src-tauri/src/lib.rs` — declarar `mod body_vars;` e registrar o comando `inspect_campaign_variables`.
- Modify: `src-tauri/src/db.rs` — migração `ExtraFieldsJson`, `Contact.extra_fields`, `import_contacts_with_fields`, `campaign_sheet_columns`, `mark_contact_blocked_missing_var`.
- Modify: `src-tauri/src/commands.rs` — `import_campaign_contacts` recebendo `extra_fields`, comando `inspect_campaign_variables`, validação `campaign_message_error_for_campaign` em `start_campaign`.
- Modify: `src-tauri/src/dispatcher.rs` — renderização de `extra_fields` por contato, preservação pós-IA e portão final `blocked_missing_var` antes de reservar chip.
- Modify: `src/pages/CampaignsTab.tsx` — parser `[...]`/`{...}`, badges de origem por variável, envio de `extraFields` na importação (e preservação no modo `"add"`), bloqueio de UI para marcadores sem origem.

---

### Task 1: Motor puro de variáveis e detecção residual (`body_vars.rs`)

**Files:**
- Create: `src-tauri/src/body_vars.rs`
- Modify: `src-tauri/src/lib.rs:1-35`
- Test: `src-tauri/src/body_vars.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: nenhum módulo interno (módulo puro sem I/O)
- Produces:
  - `pub enum VarOrigin { ContactName, SheetColumn(String), Konfiansa(String), Unknown }`
  - `pub struct TemplateVar { pub raw: String, pub key: String, pub origin: VarOrigin }`
  - `pub fn normalize_var_key(name: &str) -> String`
  - `pub fn extract_template_vars(text: &str, use_spintax: bool) -> Vec<String>`
  - `pub fn classify_template_vars(text: &str, use_spintax: bool, sheet_columns: &[String], konfiansa_enabled: bool) -> Vec<TemplateVar>`
  - `pub fn render_contact_vars(text: &str, contact_name: &str, extra_fields: &HashMap<String, String>) -> String`
  - `pub fn find_unresolved_markers(text: &str) -> Vec<String>`

- [ ] **Step 1: Escrever os testes unitários que falham em `src-tauri/src/body_vars.rs`**

Cobrir: `extract_template_vars` capturando `[EMPRESA]`, `[DATA CONVIDADA]`, `{PROCESSO}`, `{{CNPJ}}`, `<TITULO>` e ignorando `Prezado(a)`, `(SPC/Serasa)` e `{Oi|Olá}` quando `use_spintax=true`; `classify_template_vars` casando `"Razão Social"` com `[RAZAO SOCIAL]` (`SheetColumn`), `{nome}` com `ContactName`, e bloqueando variáveis Konfiansa (`[PROCESSO]`, `[TITULOS]`) como `Unknown` quando `konfiansa_enabled=false`; `render_contact_vars` substituindo `[DATA CONVIDADA]` pela coluna normalizada e deixando marcador ausente sem substituir; `find_unresolved_markers` detectando sobras `[...]`, `{...}`, `{{...}}`, `<...>` após renderização sem acusar falso positivo em parênteses comuns.

- [ ] **Step 2: Registrar `mod body_vars;` em `src-tauri/src/lib.rs` e rodar o teste esperando falha de compilação**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 body_vars` (em `src-tauri`)
Expected: FAIL porque as funções de `body_vars.rs` ainda não estão implementadas.

- [ ] **Step 3: Implementar `src-tauri/src/body_vars.rs`**

Regras exatas:
- `normalize_var_key`: trim, remove diacríticos básicos PT-BR (`áàâãä->a`, `éèêë->e`, `íìîï->i`, `óòôõö->o`, `úùûü->u`, `ç->c`), colapsa espaços/`_`/`-` múltiplos em único espaço, lowercase.
- `extract_template_vars`: aceita delimitadores `[...]` (comprimento interno `>= 2`, ao menos 1 letra, sem quebra de linha), `{...}` (exceto quando contém `|` e `use_spintax == true`), `{{...}}`, `<...>` (comprimento interno `>= 2`, letras/números/espaço/`_`/`-`, para não pegar operadores matemáticos soltos como `< 5`). Parênteses `(...)` nunca são capturados.
- Apelidos de nome (`nome`, `nome devedor`, `primeiro nome`, `cliente`, `devedor`) mapeiam para `VarOrigin::ContactName`; `KONFIANSA_KEYS = ["empresa", "cnpj", "processo", "titulos", "vencimento"]` mapeiam para `VarOrigin::Konfiansa` somente quando `konfiansa_enabled == true` (se a planilha tiver coluna com o mesmo nome, `SheetColumn` tem prioridade em campanhas manuais); caso contrário `VarOrigin::Unknown`.
- `render_contact_vars`: substitui todos os marcadores cujo `normalize_var_key` bata com uma chave não vazia em `extra_fields` (ignorando valores apenas com espaços em branco, deixando o marcador para ser pego por `find_unresolved_markers` se estiver vazio).

- [ ] **Step 4: Rodar os testes de `body_vars` até passar**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 body_vars`
Expected: PASS em todos os testes do módulo `body_vars::tests`.

- [ ] **Step 5: Commit**

```bash
git add src-tauri/src/body_vars.rs src-tauri/src/lib.rs
git commit -m "feat(esfera): add body_vars parser and unresolved marker guard"
```

---

### Task 2: Persistência de colunas extras da planilha e status de bloqueio no banco (`db.rs`)

**Files:**
- Modify: `src-tauri/src/db.rs:426-436, 1252-1270, 1682-1695, 3708-3865, 3920-3980`
- Test: `src-tauri/src/db.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `crate::body_vars::normalize_var_key`
- Produces:
  - `Contact.extra_fields: std::collections::HashMap<String, String>` (`#[serde(default)]`)
  - `pub fn import_contacts_with_fields(&self, campaign_id: i32, contacts_list: Vec<(String, String, String, std::collections::HashMap<String, String>)>) -> Result<(), String>`
  - `pub fn campaign_sheet_columns(&self, campaign_id: i32) -> Result<Vec<String>, String>`
  - `pub fn mark_contact_blocked_missing_var(&self, contact_id: i32, campaign_id: i32, reason: &str) -> Result<(), String>`

- [ ] **Step 1: Escrever os testes que falham em `src-tauri/src/db.rs`**

Cobrir:
1. Migração aditiva de banco sem `ExtraFieldsJson` preservando contatos existentes com `extra_fields` vazio.
2. `import_contacts_with_fields` gravando JSON válido e `get_contacts` / `try_get_pending_contacts` retornando `extra_fields` preenchido; `import_contacts` e `import_contacts_with_documents` continuando compatíveis.
3. `campaign_sheet_columns` retornando união ordenada de colunas encontradas nos contatos ativos da campanha.
4. `mark_contact_blocked_missing_var` marcando `Status='blocked_missing_var'`, gravando o motivo auditável em `CustomMessage`, atualizando `FailedContacts`/`UpdatedAt` (ou mantendo contagem correta de pendentes = 0 para não entrar em loop) sem incrementar `ESF_ChipAttempt`.

- [ ] **Step 2: Rodar o teste esperando falha**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 extra_fields`
Expected: FAIL por campo e métodos ausentes em `Database` e `Contact`.

- [ ] **Step 3: Implementar migração e métodos em `src-tauri/src/db.rs`**

Adicionar `ExtraFieldsJson TEXT DEFAULT '{}'` na criação e no bloco `ALTER TABLE ESF_Contact` (`db.rs:1682`), mapear `COALESCE(NULLIF(ExtraFieldsJson,''),'{}')` em todos os `SELECT` que constroem `Contact` (`get_contacts`, `get_pending_contacts`, `try_get_pending_contacts`, `get_next_pending_contact`), implementar `import_contacts_with_fields` delegando de `import_contacts_with_documents`, `campaign_sheet_columns`, e `mark_contact_blocked_missing_var` via transação com atualização de `UpdatedAt`.

- [ ] **Step 4: Rodar os testes de `db.rs` até passar**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 extra_fields`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src-tauri/src/db.rs
git commit -m "feat(esfera): persist ExtraFieldsJson per contact and blocked_missing_var status"
```

---

### Task 3: Validação no backend e comando de inspeção de variáveis (`commands.rs` + `lib.rs`)

**Files:**
- Modify: `src-tauri/src/commands.rs:2247-2263, 4248-4310, 4360-4410`
- Modify: `src-tauri/src/lib.rs` (registrar `inspect_campaign_variables`)
- Test: `src-tauri/src/commands.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `crate::body_vars::{classify_template_vars, VarOrigin}`, `Database::{import_contacts_with_fields, campaign_sheet_columns, get_contacts}`
- Produces:
  - `#[derive(Serialize)] pub struct InspectedVariable { pub raw: String, pub origin: String, pub source_label: String, pub missing_contacts: usize }`
  - `#[tauri::command] pub fn inspect_campaign_variables(state, token, campaign_id: i32, greeting: String, message: String, closing: String, use_spintax: bool) -> Result<Vec<InspectedVariable>, String>`
  - `fn campaign_message_error_with_columns(campaign: &Campaign, hourly: i64, daily: i64, sheet_columns: &[String]) -> Option<String>`

- [ ] **Step 1: Escrever testes em `src-tauri/src/commands.rs`**

Cobrir:
1. Caso Biomedical: corpo com `[DATA CONVIDADA]` sem coluna correspondente bloqueia em `campaign_message_error_with_columns` com mensagem clara nomeando `[DATA CONVIDADA]`.
2. Mesmo corpo `[DATA CONVIDADA]` passa quando `sheet_columns` contém `"Data Convidada"`.
3. `[EMPRESA]` ou `Prezado(a) cliente, (SPC/Serasa)` nunca gera falso positivo.
4. Variável `{PROCESSO}` ou `[TITULOS]` sem origem continua bloqueada em campanhas manuais (`konfiansa_enabled = false`).
5. Convivência `{Oi|Olá} [NOME], sua visita em [DATA CONVIDADA]` com `use_spintax = true` e coluna `"Data Convidada"` passa sem erro.
6. Testes antigos de `campaign_message_error` continuam verdes (via wrapper `sheet_columns = &[]`).

- [ ] **Step 2: Rodar os testes de `commands.rs` esperando falha**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 campaign_message_error`
Expected: FAIL nos novos casos de `[...]` e colunas de planilha.

- [ ] **Step 3: Implementar alterações em `commands.rs` e registrar em `lib.rs`**

- Estender `import_campaign_contacts` com parâmetro opcional `extra_fields: Option<Vec<HashMap<String, String>>>` para manter 100% retrocompatibilidade com chamadas antigas.
- Em `campaign_message_error_with_columns`, substituir a checagem isolada `AiEngine::unknown_variables` por `body_vars::classify_template_vars(text, campaign.use_spintax, sheet_columns, false)`, reportando cada `VarOrigin::Unknown` com instrução clara sobre preencher via planilha ou corrigir o marcador.
- Atualizar `start_campaign` para carregar `let cols = db.campaign_sheet_columns(campaign_id)?;` e validar com `campaign_message_error_with_columns(&campaign, hourly, daily, &cols)`.
- Expor `inspect_campaign_variables` contando em quantos contatos pendentes da campanha falta valor não vazio para cada variável `SheetColumn` (e `ContactName`).

- [ ] **Step 4: Rodar os testes de `commands.rs` até passar**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 campaign_message_error`
Expected: PASS em todos os testes antigos e novos.

- [ ] **Step 5: Commit**

```bash
git add src-tauri/src/commands.rs src-tauri/src/lib.rs
git commit -m "feat(esfera): validate body variables against sheet columns on save/start"
```

---

### Task 4: Portão final fail-closed pré-envio por contato (`dispatcher.rs`)

**Files:**
- Modify: `src-tauri/src/dispatcher.rs:1246-1299, 2152-2220` (e ponto antes da reserva de chip no loop de disparo)
- Test: `src-tauri/src/dispatcher.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `crate::body_vars::{render_contact_vars, find_unresolved_markers}`, `Database::mark_contact_blocked_missing_var`
- Produces: `pub(crate) fn finalize_contact_message(template_text: &str, contact: &crate::db::Contact) -> Result<String, String>` (valida placeholders substituídos + ausência de marcadores residuais `[...]`, `{...}`, `{{...}}`, `<...>` + `contains_link`)

- [ ] **Step 1: Escrever testes unitários em `src-tauri/src/dispatcher.rs`**

Cobrir:
1. Template com `[DATA CONVIDADA]` e `{nome}` + `Contact` com `extra_fields = {"Data Convidada": "10/12"}` gera texto limpo em `finalize_contact_message`.
2. Contato com `extra_fields` vazio para `[DATA CONVIDADA]` retorna `Err` listando `[DATA CONVIDADA]` (bloqueia antes de reservar chip ou chamar `AdbManager`).
3. Texto devolvido por IA contendo `{nome}` ou `[EMPRESA]` ou `<TITULO>` residual é barrado por `finalize_contact_message` antes do envio HCI.
4. Valor da planilha contendo link (`https://...` ou `wa.me/...`) é bloqueado após substituição (`contains_link`).
5. Quando `build_message_with_wait` roda com `use_ai = true`, o placeholder `[COLUNA]` é mantido até `finalize_contact_message` (ou substituído após a variação de IA de forma determinística por contato, sem vazar valores de um contato para o pool da IA!).

- [ ] **Step 2: Rodar os testes esperando falha**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 finalize_contact_message`
Expected: FAIL porque `finalize_contact_message` ainda não existe.

- [ ] **Step 3: Implementar `finalize_contact_message` e integrá-lo em `dispatcher.rs`**

- Garantir que `ai_variant_waiting` / pool da IA nunca receba dados privados da planilha de um contato específico (preservar marcadores `[COLUNA]` durante a variação da IA ou instruir preservação literal, substituindo `extra_fields` + `contact_name` **por contato** em `finalize_contact_message` depois da IA).
- Antes do portão de chip (`reserve_chip_attempt`), chamar `finalize_contact_message(&msg, &next_contact)`. Em caso de `Err(reason)`, marcar o contato via `db_arc.mark_contact_blocked_missing_var(next_contact.id, campaign.id, &reason)`, emitir evento de progresso/aviso apropriado e continuar para o próximo contato sem gastar cota do chip e sem pausar a campanha.

- [ ] **Step 4: Rodar os testes do `dispatcher.rs` até passar**

Run: `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0 dispatcher`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src-tauri/src/dispatcher.rs
git commit -m "feat(esfera): enforce fail-closed per-contact variable gate in dispatcher"
```

---

### Task 5: Identificador visual de corpo e importação de colunas na UI (`CampaignsTab.tsx`)

**Files:**
- Modify: `src/pages/CampaignsTab.tsx:775-958, 3590-3625` (e editor/modal de campanha onde `messageIssues` é exibido)
- Modify: `src/types.ts` (se `Contact` tipar `extraFields?: Record<string, string>`)

**Interfaces:**
- Consumes: comandos backend `import_campaign_contacts(..., extraFields)` e `inspect_campaign_variables(...)`
- Produces: parser espelhado `[...]`/`{...}` em `CampaignsTab.tsx`, captura e preservação de `extraFields` em `doImport`, painel de selos/badges por variável na edição de campanha bloqueando salvar/iniciar quando houver variável sem origem.

- [ ] **Step 1: Atualizar `src/pages/CampaignsTab.tsx` (parser + importação de `extraFields` + UI de selos)**

- Espelhar a gramática de `body_vars.rs` no frontend: capturar `[...]`, `{...}` (fora de spintax quando `useSpintax` ligado), `{{...}}`, `<...>`, ignorando `Prezado(a)` e `(SPC/Serasa)`.
- Na importação de planilha (`doImport` em `CampaignsTab.tsx:3591-3615`), construir `extraFields` como array de objetos `Record<string, string>` contendo todas as colunas da planilha por linha (e no modo `"add"`, preservar `c.extraFields ?? {}` para os contatos já pendentes mantidos), passando `extraFields` em `api("import_campaign_contacts", ...)`.
- No editor de mensagem da campanha, chamar `inspect_campaign_variables` (e usar validação local reativa em tempo real) para renderizar os selos de cada variável detectada:
  - Verde: `Nome do contato` ou `Planilha: <coluna>`
  - Âmbar: `Planilha: <coluna> (<N> contato(s) vazio(s))` (avisa que contatos vazios serão bloqueados no disparo)
  - Vermelho (bloqueante em `messageIssues`): `Sem origem configurada — só pode enviar após preencher via planilha ou Konfiansa`.
- Manter compatibilidade visual e testes manuais de formulário sem alterar o fluxo HCI nem textos de `OPT_OUT_TEXT`.

- [ ] **Step 2: Rodar verificação TypeScript e suíte Rust completa em isolamento**

Run (frontend em raiz): `npx tsc --noEmit`
Run (backend em `src-tauri`): `cargo test --lib -j 2 --config profile.dev.package.esfera_v3.debug=0` (com `CARGO_INCREMENTAL=0`)
Expected: `npx tsc --noEmit` sai com código `0` sem erros; `cargo test --lib` passa integralmente (`0 failed`, exceto testes explicitamente `#[ignore]` preexistentes).

- [ ] **Step 3: Commit**

```bash
git add src/pages/CampaignsTab.tsx src/types.ts
git commit -m "feat(esfera): show body variable origins and forward extraFields from sheet"
```

---

## Self-Review

- **Spec coverage:** cobre 100% do Módulo 1 e Fase 1 do design doc (gramática `[...]`/`{...}`/`{{...}}`/`<...>`, sem falso positivo em `Prezado(a)`/`(SPC/Serasa)`, persistência `ExtraFieldsJson`, barreira 1 na UI + `start_campaign`, barreira 2 por contato no `dispatcher.rs`, status `blocked_missing_var`, compatibilidade retroativa). Fases 2 (VPS) e 3 (Régua Ao Vivo + vínculo Konfiansa) ficam para os planos seguintes na sequência combinada com o dono.
- **Type & name consistency:** `body_vars::{VarOrigin, TemplateVar, normalize_var_key, extract_template_vars, classify_template_vars, render_contact_vars, find_unresolved_markers}`, `Contact.extra_fields`, `import_contacts_with_fields`, `campaign_sheet_columns`, `mark_contact_blocked_missing_var`, `inspect_campaign_variables`, `campaign_message_error_with_columns`, `finalize_contact_message` — todos consistentes entre tasks.
- **Proporcionalidade:** plano enxuto, sem transcrição de implementações óbvias, com interfaces e testes claros para execução autônoma via `subagent-driven-development`.
