# Rota de Supressões e Ajuste de Retorno sem SAIR (Fase 2 — VPS + Hub) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Expor uma rota somente leitura autenticada na VPS (via `hub-standalone:8443` -> `marcela:8791`) para a Régua Ao Vivo checar em tempo real conversas ativas, arquivadas e opt-outs por CNPJ e por telefone, e adaptar `retorno_ia.py` para reconhecer respostas aos avisos de 15d e 30d da Régua mesmo sem a palavra `SAIR` no texto enviado.

**Architecture:** Um módulo focado `bot/regua_supressoes.py` em `PAFIXA-ATENDIMENTO` lê em modo somente leitura `marcela.sqlite`, `retorno_ia.sqlite`, `atendimentos.sqlite`, `whaticket.sqlite` e `optouts.json`, retornando decisão agregada por CNPJ (`conversa_ativa`, `arquivada`, `aguardando_humano`) e detalhada por telefone (`optout`, `arquivada`, `conversa_ativa`) sem expor textos de conversas. `bot/marcela.py` expõe `POST /internal/esfera/supressoes` sob `x-marcela-token`; `hub-standalone` expõe `POST /api/desktop/regua/supressoes` atrás de `authorize_manage` encaminhando internamente para `marcela`; `bot/retorno_ia.py` reconhece avisos da Régua sem `SAIR` tanto na descoberta quanto em `humano_atendendo`.

**Tech Stack:** Python 3.12 (sqlite3 read-only, pytest) em `PAFIXA-ATENDIMENTO`; Rust (axum, reqwest, tokio) em `D:\Novo\Esfera v3\hub-standalone`.

**Spec:** `D:\Novo\Esfera v3\docs\superpowers\specs\2026-11-24-regua-ao-vivo-tecnoponto-design.md` (Módulo 3 e Fase 2)

## Global Constraints

- Base obrigatória em `PAFIXA-ATENDIMENTO`: produção atual (`d5569e4`, branch `vicenzzopalma/whatsapp-da-conversa` — nunca o `master` antigo).
- Leitura estritamente **somente leitura** (`mode=ro`) nos bancos auxiliares (`retorno_ia.sqlite`, `atendimentos.sqlite`, `whaticket.sqlite`) — nunca criar nem escrever nessas bases a partir de `regua_supressoes.py`.
- Zero texto de conversa, zero PII e zero segredos na resposta da rota, nos testes e nos logs.
- **Fail-closed:** erro de leitura em qualquer fonte obrigatória ou erro de rede/HTTP entre `hub-standalone` e `marcela` devolve erro explícito (HTTP 502/503 ou `{"ok": false, "erro": ...}`), nunca um falso `"suprimido": false`.
- Regra de escopo aprovada pelo dono: `conversa_ativa`, `aguardando_humano` e `arquivada` em qualquer telefone bloqueiam o **CNPJ inteiro** (`cnpj_suprimido = true`); `optout` bloqueia **apenas aquele telefone** (`telefones[tel].optout = true`, sem setar `cnpj_suprimido` por si só).
- **Zero deploy na VPS** nesta etapa (tudo testado em isolamento com rede bloqueada).

## Review Focus

- Resolução de variações de telefone (9º dígito, DDI `55`, `@s.whatsapp.net` e LIDs via tabela `lids` de `marcela.sqlite`) garantindo que um chat arquivado por LID suprima o telefone/CNPJ correspondente -> testado na **Task 1**.
- Isolamento da regra do dono: `optout` em 1 telefone retorna `telefones[tel].optout = true` com `cnpj_suprimido = false` (quando nenhum outro motivo de CNPJ existir), enquanto `arquivada` ou `conversa_ativa` em 1 telefone marca `cnpj_suprimido = true` -> testado na **Task 1**.
- Banco auxiliar ausente ou corrompido (ex.: `whaticket.sqlite` ilegível quando configurado) -> comportamento **fail-closed** (`ok: false` / HTTP 503), nunca retorna "livre" por acidente -> testado nas **Tasks 1 e 2**.
- `retorno_ia.py`: aviso de `15d` ou `30d` sem a palavra `SAIR` no texto enviado pelo chip **não** dispara `humano_atendendo = True` (nem em `saidas` nem em `antes`), mas uma mensagem manual comum de negociador no mesmo chip (sem assinatura de Régua nem `SAIR`) continua disparando `humano_atendendo = True` -> testado na **Task 3**.
- `hub-standalone`: validação rigorosa de payload (`janela_dias` entre 1 e 30, `itens` entre 1 e 500), autenticação `authorize_manage`, zero vazamento do `MARCELA_TOKEN` em logs/erros e propagação limpa de falha fail-closed (502/503) quando `marcela:8791` está inacessível -> testado na **Task 4**.

---

## File Structure

### Parte 2A (`PAFIXA-ATENDIMENTO`)
- Create: `bot/regua_supressoes.py` — agregador somente leitura de supressões por CNPJ e telefone + fail-closed.
- Modify: `bot/marcela.py:7530-7589` — registrar `POST /internal/esfera/supressoes` em `ROTAS_POST` (devolvendo HTTP 503 se `resposta.get("ok") is False` por falha de fonte, ou HTTP 400 em payload inválido).
- Modify: `bot/retorno_ia.py:69-72, 505-575, 718-729` — helper `_eh_saida_disparo_ou_regua(texto, conv=None)` + suporte a origem `regua_15d`/`regua_30d` na descoberta e em `humano_atendendo` / `_saidas_manuais_antes`.
- Modify: `infra/vps/docker-compose.yml` — documentar/adicionar volumes `:ro` opcionais de `whaticket.sqlite` e envs (`MARCELA_SUPRESSOES_RETORNO_DB`, `MARCELA_SUPRESSOES_ATEND_DB`, `MARCELA_SUPRESSOES_VERITAS_DB`, `MARCELA_SUPRESSOES_OPTOUTS_JSON`) no serviço `marcela` (somente no arquivo do branch, sem aplicar na VPS).
- Create: `bot/test_regua_supressoes.py` — suíte TDD para `regua_supressoes.py` e rota `/internal/esfera/supressoes`.
- Modify: `bot/test_retorno_ia.py` — testes para reconhecimento de avisos `15d` e `30d` sem `SAIR`.

### Parte 2B (`Esfera v3` / `hub-standalone`)
- Modify: `hub-standalone/src/tls_server.rs:135-145` — registrar `.route("/api/desktop/regua/supressoes", post(crate::evolution_relay::regua_supressoes))`.
- Modify: `hub-standalone/src/evolution_relay.rs` — handler `pub async fn regua_supressoes(...)` + validação pura `regua_supressoes_validar(...)` + proxy para `MARCELA_INTERNAL_URL` (default `http://127.0.0.1:18791`) com `x-marcela-token` + testes unitários.

---

### Task 1 (Parte 2A): Módulo `bot/regua_supressoes.py` (leitura de supressões + fail-closed)

**Files:**
- Create: `bot/regua_supressoes.py`
- Create: `bot/test_regua_supressoes.py`

**Interfaces:**
- Consumes: `bot.marcela` (`conversa_arquivada`, `_variantes_telefone`, `_chaves_do_remoto`, `iso`), `bot.optout` (`chave_devedor`)
- Produces:
  - `def consultar_lote(c_marcela, corpo, agora_, *, fontes=None) -> dict`
  - Formato de entrada: `{"janela_dias": 7, "itens": [{"documento": "12345678000190", "telefones": ["5547999998888"]}]}`
  - Formato de saída OK:
    ```json
    {
      "ok": true,
      "janela_dias": 7,
      "resultados": {
        "12345678000190": {
          "cnpj_suprimido": false,
          "motivos_cnpj": [],
          "ultimo_evento_em": null,
          "telefones": {
            "5547999998888": {
              "optout": true,
              "arquivada": false,
              "conversa_ativa": false,
              "aguardando_humano": false
            }
          }
        }
      },
      "limitacoes": ["canal_1722_sem_chats_arquivados"]
    }
    ```
  - Formato de erro fail-closed: `{"ok": false, "erro": "...", "codigo_http": 503}` (ou `400` para payload inválido).

- [ ] **Step 1: Escrever testes falhando em `bot/test_regua_supressoes.py`**

Cobrir: (a) CNPJ limpo -> `cnpj_suprimido=False`; (b) conversa arquivada por LID em `chats_arquivados` + tabela `lids` -> `arquivada=True` e `cnpj_suprimido=True`; (c) mensagem recente (< `janela_dias`) em `marcela.sqlite` ou encaminhamento/comprovante pendente -> `conversa_ativa`/`aguardando_humano` e `cnpj_suprimido=True`; (d) mensagem antiga (> `janela_dias`) não suprime; (e) `optout` em `optout_marcela`, `optouts.json`, `atendimentos.sqlite` ou `retorno_ia_supressao` em 1 telefone -> `telefones[tel].optout=True`, `cnpj_suprimido=False`, outro telefone do mesmo CNPJ livre; (f) conversa recente no `whaticket.sqlite` + `retorno_ia_turnos` -> `conversa_ativa=True` e `cnpj_suprimido=True`; (g) fonte configurada ilegível/corrompida -> fail-closed (`ok=False`, `codigo_http=503`); (h) validação de limites (`janela_dias` fora de 1..30 ou `itens > 500` -> `ok=False`, `codigo_http=400`).

- [ ] **Step 2: Rodar `pytest bot/test_regua_supressoes.py -v` esperando falha**

Run: `pytest bot/test_regua_supressoes.py -v`
Expected: FAIL (`ModuleNotFoundError: No module named 'bot.regua_supressoes'`).

- [ ] **Step 3: Implementar `bot/regua_supressoes.py`**

Abrir bancos auxiliares sempre com `sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=5)`. Normalizar documentos (só dígitos) e telefones (via `M._variantes_telefone` e `optout.chave_devedor`). Nunca incluir textos de mensagens na saída.

- [ ] **Step 4: Rodar `pytest bot/test_regua_supressoes.py -v` até passar**

Run: `pytest bot/test_regua_supressoes.py -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add bot/regua_supressoes.py bot/test_regua_supressoes.py
git commit -m "feat(marcela): add read-only regua_supressoes module with fail-closed checks"
```

---

### Task 2 (Parte 2A): Rota HTTP `POST /internal/esfera/supressoes` em `bot/marcela.py` e volumes em `docker-compose.yml`

**Files:**
- Modify: `bot/marcela.py:7530-7589`
- Modify: `infra/vps/docker-compose.yml:286-333`
- Modify: `bot/test_regua_supressoes.py`

**Interfaces:**
- Consumes: `bot.regua_supressoes.consultar_lote`
- Produces: rota HTTP `POST /internal/esfera/supressoes` sob `x-marcela-token`, retornando HTTP 200 (sucesso), 400 (entrada inválida) ou 503 (falha fail-closed de fonte).

- [ ] **Step 1: Escrever teste de rota HTTP (loopback/mock handler) em `bot/test_regua_supressoes.py`**

Testar: sem `x-marcela-token` -> 401; token válido + lote válido -> 200 com `ok=True`; payload inválido -> 400; falha de fonte -> 503 com `ok=False`.

- [ ] **Step 2: Rodar o teste esperando falha**

Run: `pytest bot/test_regua_supressoes.py -k rota -v`
Expected: FAIL (404 rota não registrada).

- [ ] **Step 3: Registrar `/internal/esfera/supressoes` em `bot/marcela.py` e documentar env/volumes `:ro` em `infra/vps/docker-compose.yml`**

Em `Manipulador.do_POST`, respeitar `resposta.get("codigo_http")` (400/503) quando presente na resposta da rota (sem quebrar nenhuma rota existente, que segue retornando 200).

- [ ] **Step 4: Rodar `pytest bot/test_regua_supressoes.py bot/test_marcela.py -v`**

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add bot/marcela.py infra/vps/docker-compose.yml bot/test_regua_supressoes.py
git commit -m "feat(marcela): expose POST /internal/esfera/supressoes behind x-marcela-token"
```

---

### Task 3 (Parte 2A): Reconhecimento de avisos 15d/30d sem `SAIR` em `bot/retorno_ia.py`

**Files:**
- Modify: `bot/retorno_ia.py:69-72, 505-575, 718-729`
- Modify: `bot/test_retorno_ia.py`

**Interfaces:**
- Consumes: `bot.optout._norm`, `devedores.json` (`origem` opcional `regua_15d`/`regua_30d`)
- Produces: `def eh_saida_disparo(texto, conv=None) -> bool` (usado em `humano_atendendo` e `_saidas_manuais_antes`)

- [ ] **Step 1: Escrever testes falhando em `bot/test_retorno_ia.py`**

Cobrir:
1. Saída de aviso `15d` (sem `SAIR`, contendo *"fatura esta vencida"* e *"liberado o sistema da tecnoponto"*) -> `humano_atendendo` retorna `False`.
2. Saída de aviso `30d` (sem `SAIR`, contendo *"aviso de negativacao e protesto"* e *"spc/serasa"* / *"protesto em cartorio"*) -> `humano_atendendo` retorna `False`.
3. Saída manual comum de negociador no mesmo chip (*"Oi, consegue pagar hoje?"*, sem `SAIR` e sem assinatura da Régua) -> `humano_atendendo` continua retornando `True`!
4. Chip livre com vínculo `origem="regua_30d"` em `devedores.json` descobre a conversa mesmo sem `_MARCADOR` `SAIR` no VERITAS (preservando bloqueio de `conexoes_marcela` e `CHIPS_PROTEGIDOS` quando manual).

- [ ] **Step 2: Rodar os testes novos em `bot/test_retorno_ia.py` esperando falha**

Run: `pytest bot/test_retorno_ia.py -k regua -v`
Expected: FAIL (`humano_atendendo` retorna `True` porque falta `_MARCADOR`).

- [ ] **Step 3: Implementar `eh_saida_disparo` e integrá-lo em `bot/retorno_ia.py`**

Adicionar regexes normalizados `_REGUA_15D` e `_REGUA_30D` com alta especificidade (exigindo combinação de termos próprios dos avisos da Régua Tecnoponto para nunca dar falso positivo em fala humana normal!) e aceitar também marcador de origem `regua_15d`/`regua_30d` vindo do vínculo em `devedores.json`.

- [ ] **Step 4: Rodar suíte completa `pytest bot/test_retorno_ia.py bot/test_regua_supressoes.py bot/test_marcela.py bot/test_marcela_arquivadas.py -v` (rede bloqueada)**

Expected: PASS (0 falhas).

- [ ] **Step 5: Commit**

```bash
git add bot/retorno_ia.py bot/test_retorno_ia.py
git commit -m "feat(retorno_ia): recognize 15d/30d cadence notices without SAIR"
```

---

### Task 4 (Parte 2B): Proxy autenticado no `hub-standalone` (`POST /api/desktop/regua/supressoes`)

**Files:**
- Modify: `hub-standalone/src/tls_server.rs:135-145`
- Modify: `hub-standalone/src/evolution_relay.rs`
- Test: `hub-standalone/src/evolution_relay.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `authorize_manage`, `reply`, `fail` em `evolution_relay.rs`, envs `MARCELA_INTERNAL_URL` (default `http://127.0.0.1:18791`) e `MARCELA_TOKEN`
- Produces:
  - `pub fn regua_supressoes_validar(body: &serde_json::Value) -> Result<serde_json::Value, String>`
  - `pub async fn regua_supressoes(State((db, _)): State<(Arc<Database>, u16)>, headers: HeaderMap, Json(body): Json<serde_json::Value>) -> Result<Response, Response>`
  - Rota TLS: `POST /api/desktop/regua/supressoes`

- [ ] **Step 1: Escrever testes unitários em `hub-standalone/src/evolution_relay.rs`**

Cobrir: `regua_supressoes_validar` aceitando lote válido (`janela_dias` 1..30, `itens` 1..500 com `documento` e `telefones`), rejeitando `itens` vazio ou `> 500`, rejeitando `janela_dias` 0 ou `> 30`, rejeitando item sem `documento` e sem `telefones`; e erro de ausência de `MARCELA_TOKEN` falhando fechado (HTTP 503 sem vazar segredo).

- [ ] **Step 2: Rodar `cargo test` em `hub-standalone` esperando falha**

Run (em `hub-standalone`): `cargo test -j 1 regua_supressoes`
Expected: FAIL porque função ainda não existe.

- [ ] **Step 3: Implementar `regua_supressoes_validar` + `regua_supressoes` em `evolution_relay.rs` e registrar rota em `tls_server.rs`**

Encaminhar via `reqwest::Client` com timeout curto (20s), header `x-marcela-token` lido de `MARCELA_TOKEN`, sem logar o token, repassando status 200 ou falhando fechado com 502/503 em erro de rede ou status != 200.

- [ ] **Step 4: Rodar `cargo test -j 1` completo em `hub-standalone`**

Expected: PASS (0 falhas).

- [ ] **Step 5: Commit**

```bash
git add hub-standalone/src/tls_server.rs hub-standalone/src/evolution_relay.rs
git commit -m "feat(hub): proxy POST /api/desktop/regua/supressoes to marcela with fail-closed validation"
```

---

## Self-Review

- **Spec coverage:** cobre 100% do Módulo 3 e Fase 2 do design doc (endpoint `regua-supressoes` via `hub-standalone` -> `marcela:8791`, leitura `:ro` de `marcela.sqlite`, `retorno_ia.sqlite`, `atendimentos.sqlite`, `whaticket.sqlite` e `optouts.json`, regra diferenciada CNPJ vs. telefone para `optout`, fail-closed, e reconhecimento de `15d`/`30d` sem `SAIR` no `retorno_ia.py`).
- **Type & name consistency:** contrato JSON entre `hub-standalone` (`POST /api/desktop/regua/supressoes`), `marcela` (`POST /internal/esfera/supressoes`) e `bot/regua_supressoes.py` (`consultar_lote`) idêntico em todos os passos.
- **Independência:** Parte 2A (`PAFIXA-ATENDIMENTO`) e Parte 2B (`hub-standalone`) podem rodar em paralelo em workers isolados sem conflito.
