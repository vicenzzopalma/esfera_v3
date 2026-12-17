# Item 67 · Régua Ao Vivo pelo motor de envio, com posse e rodízio

> **Substituído em 17/12/2026 (ordem do dono):** o Esfera não grava mais nada no Konfiansa e não usa mais a ponte (`KonfiansaBridge`). A leitura é só por `SELECT` com o usuário `Konfiansa_BI` (`src-tauri/src/konfiansa_sql.rs`) e o histórico é registrado por uma pessoa. O que este documento diz sobre ponte, sessão e gravação de histórico não vale mais.

Branch `vicenzzopalma/regua-motor-envio-posse`, base `atualizacoes-2026-11-04` (`f106246`). Nenhuma mensagem real enviada, nenhum aparelho tocado, tela da Régua intocada.

## 1. Como o motor de campanha escolhe o aparelho hoje (base `f106246`)

- **Um trabalhador por aparelho.** `Dispatcher::start_worker` monta o plano com `device_work_plan` (`src-tauri/src/dispatcher.rs:1648`): cada aparelho online e fora da espera (`device_ready_for_campaign`, `dispatcher.rs:1615`, lista `DEVICE_UNAVAILABLE_UNTIL`) recebe as campanhas que o selecionaram. O aparelho reveza as próprias campanhas por `rotation_order` (`dispatcher.rs:190`, usado em `run_device_turn`, `dispatcher.rs:2536`).
- **O contato não escolhe aparelho.** `attempt_campaign_for_device` (`dispatcher.rs:2500`) pega o primeiro pendente livre com `ClaimRegistry::claim_first_free` (`dispatcher.rs:131`). Quem chega primeiro leva. A trava impede só dois aparelhos no mesmo telefone ao mesmo tempo.
- **Não existe hierarquia de posse no motor de campanha.** Nenhuma regra olha "aparelho da empresa x do negociador", "com quem o devedor conversou" ou "chip do último disparo". O mesmo vale para `send_cadence_message` e `pick_device` da Régua (`live_cadence.rs:1155-1163` na base: primeiro aparelho online da lista).
- **O que existe no banco e serve de posse** (usado agora pela Régua):
  - Sessão de negociador no aparelho: `ESF_DevicePermissionRequest` com `Status IN ('approved','active')` (`db.rs:1552`), a mesma da tela de permissões (`get_devices_with_active_user_map`, `db.rs:5673`).
  - Aparelho do negociador: vínculo celular e colaborador em `ESF_DeviceAssignment` (`db.rs:1540`). Sem vínculo = aparelho da empresa ou "sem dono".
  - Conversa com o devedor: `ESF_ReplyInbound(DeviceId, PhoneDigits, ReceivedAt)` gravado por `remember_reply_from` (`db.rs:3238`).
  - Chip do último disparo: `ESF_ChipAttempt.SourceDeviceId` com `Outcome='enviado'` (`db.rs:1175`, gravado em `reserve_attempt`, `db.rs:3354`).
  - `ESF_Chip.Holder` (`db.rs:1147`) é texto livre e não é usado por nenhuma regra; não entrou na hierarquia.
- **Travas antiban por aparelho no motor** (todas reaproveitadas): rede pausada `network_send_block_reason`, chip fora do envio e freio de falhas `bench_before_send` (`dispatcher.rs:1762`), freio por respostas `apply_reply_brake`, descanso `chip_cooldown_seconds`, limite por hora e dia `chip_limit_wait_seconds`, teto da rede atômico, portão da rede por aparelho e trava do aparelho `lock_device_after_gate` (`dispatcher.rs:28`).

## 2. Hierarquia aplicada na Régua

Só entre os celulares escolhidos na tela da Régua (`cfg.device_ids`, seleção existente, não mexida):

1. **Proibido (c):** negociador com sessão aprovada ou ativa no aparelho; aparelho vinculado a negociador que recebeu resposta de devedor nos últimos 7 dias (conversa humana em curso). Nunca é usado, nem com a posse.
2. **Posse (a):** aparelho que recebeu a última resposta do devedor; depois, aparelho do último envio confirmado a ele. Se estiver online e sem trava, vai por ele. Se só estiver em espera curta (até 10 min: descanso do chip, vez na rede), o item espera a próxima rodada para manter o mesmo número. Espera longa ou trava: rodízio.
3. **Rodízio justo (b):** entre os prontos (online, sem trava, sem espera), o que mandou menos avisos da Régua hoje (`cadence_load_today`, conta em `ESF_ChipAttempt`, sobrevive a reinício); no empate, o seguinte ao último usado.

Código: `choose_cadence_device` (pura) e `cadence_candidates` em `src-tauri/src/live_cadence.rs` (seção "Item 67"); consultas `cadence_debtor_posse`, `cadence_negotiator_devices`, `cadence_device_recent_reply`, `cadence_load_today` em `src-tauri/src/db.rs`; situação do aparelho `cadence_device_readiness` em `src-tauri/src/dispatcher.rs`.

## 3. Envio pelo motor das campanhas

`send_cadence_message` (`dispatcher.rs`) passa a usar o mesmo caminho de travas do disparo de campanha, na mesma ordem: rede pausada, chip fora do envio, freio de falhas, freio por respostas (`apply_reply_brake`; reduzido estende o descanso), portão da rede do aparelho, teto, trava do aparelho, descanso, intervalo da fila (`reserve_send_start`), rota pré-lote, janela e opt-out, limite do chip, teto atômico com reserva da tentativa, contato temporário, teclado nativo, digitação tecla a tecla (`send_whatsapp_parts`), origem do envio (`record_send_source`) e fechamento da tentativa. A lista de espera de aparelhos (`DEVICE_UNAVAILABLE_UNTIL`) é a mesma das campanhas, então Régua e campanha nunca digitam juntas no mesmo aparelho e um aparelho de castigo vale para as duas.

Erros em que nada foi digitado voltam com o prefixo `ESPERA:`: o item continua **aprovado**, o aparelho sai da vez por 2 min e o próximo item vai por outro aparelho. Antes eles marcavam o item como `failed`.

**Decisão:** a Régua não grava os avisos em `ESF_Contact` para o laço das campanhas pegar. O laço monta o texto de novo (IA, spintax, `finalize_contact_message`), o que quebraria o bloco jurídico travado do 30d, e não faria a revalidação no Konfiansa e na VPS na hora do envio nem o histórico no Konfiansa. A Régua usa o mesmo motor de envio (mesmas funções e travas), com a fila própria dela (`ESF_LiveCadenceItem`), como já fazia.

Mantido sem mudança: supressões pela rota `/internal/esfera/supressoes` (`fetch_vps_suppressions` e `revalidate` antes de cada envio), janela, dedupe por assinatura, CNPJ a cada 7 dias, modelo travado do 30d, log `live_cadence_log` (agora com o aparelho escolhido e o motivo: posse ou rodízio), `live_cadence_mark_sent` e histórico no Konfiansa.

## 4. Testes

Ver a seção de resultado no fim deste arquivo.

- `posse_rodizio_tests` (`live_cadence.rs`): conversa vence último envio; posse fora da seleção ou offline cai no rodízio; espera curta aguarda e longa ou trava segue; rodízio justo entre 4 aparelhos (12 avisos, 3 para cada, em ordem); limites e antiban; negociador nunca usado; supressão bloqueia antes da escolha.
- `regua_posse_db_tests` (`db.rs`): posse lida do banco (resposta e envio confirmado; falha não dá posse); candidatos só os escolhidos, offline, sessão de negociador e vínculo com conversa recente; carga do dia só da Régua; descanso vira espera e chip banido vira trava.

## 5. Pendências

- Build com `npm run tauri build` e backup `.antes-item67` (ver resultado no fim).
- Prova ao vivo só com o número de teste do dono (75988052539), com a Régua em simulação desligada e um aparelho escolhido.

## Resultado (26/11/2026)

- Commits: `63282c9` (escolha por posse e rodízio, envio com as travas do motor, testes, este relatório) e `717b0e9` (teste sintético do dono pela mesma escolha; aviso de compilação).
- `cargo test --lib` (alvo `E:\cargo-target-item42`, `-j 1`): **534 ok, 0 falhas, 3 ignorados**, incluindo os 11 testes novos.
- Esfera fechado antes do build (nenhum processo `esfera_v3`). Backup `D:\Novo\Esfera v3\src-tauri\target\release\esfera_v3.antes-item67.exe` (SHA-256 `5FC2B848...F595446B`, o exe de 26/11 08:42).
- Build: `npm run tauri build` no worktree, alvo `D:\Novo\Esfera v3\src-tauri\target`, `CARGO_BUILD_JOBS=1`, LTO off, `CODEGEN_UNITS=16` (RAM baixa, igual ao Item 36).
- Atalhos (`%LOCALAPPDATA%\esfera_v3` e `D:\Programs Files`) não foram trocados: seguem no exe do Item 36 (`C75DE4BD...150430A`), como já estavam antes do exe de 08:42.
- **Build ok** em 9 min 15 s (saída 0). Exe novo: `D:\Novo\Esfera v3\src-tauri\target\release\esfera_v3.exe`, 25.344.000 bytes, 26/11/2026 16:39:29, SHA-256 `1860088236FBAE5D0469584DF0712F872E2355EE27F066D0C4C7E9FC0FB646E2`. Esfera não foi aberto.
