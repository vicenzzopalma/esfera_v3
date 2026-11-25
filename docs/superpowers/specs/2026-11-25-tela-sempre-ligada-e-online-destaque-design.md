# Design Curto: Tela 100% Ligada (USB + Wi-Fi na Bateria) e Destaque de Celulares Online na Régua Ao Vivo

**Data:** 2026-11-25
**Status:** Aprovado pelo dono em chat (25/11 13:36 BRT: *"enquanto eu não tenho o hub usb preciso que ele fique mesmo fora de conexão usb"*)
**Item Orca:** #32

## Intenção e Porquê
1. Hoje celulares conectados apenas por Wi-Fi (fora do cabo USB, na bateria) apagam a tela pelo `screen_off_timeout` padrão (ex.: 60 s no aparelho 10), caem no bloqueio e interrompem disparos em andamento. Enquanto o Esfera v3 estiver aberto, **todos** os aparelhos online (USB e Wi-Fi na bateria) devem permanecer com a tela 100% ligada.
2. Na tela da **Régua Ao Vivo**, os botões de celulares `online` (`4`, `10`, `12`) ficaram misturados entre 10 celulares `offline` na mesma cor cinza, dificultando encontrá-los.

## Abordagens Consideradas
- **A (Escolhida): Dupla camada no `adb_manager.rs` (USB + Wi-Fi na bateria) + restauração limpa no encerramento + ordenação/destaque na UI.**
  - Ao detectar aparelho online e num vigia periódico (~45 s): aplica `svc power stayon true`, salva o `screen_off_timeout` original (ignorando valores já elevados `>= 600_000` ms usando fallback `60_000` ms) e eleva `screen_off_timeout` para `2147483647` (com fallback `1800000` se o aparelho rejeitar).
  - Se `dumpsys power` indicar tela apagada (`Asleep`/`Dozing`/`OFF`), envia `KEYCODE_WAKEUP` (nunca `input tap`, nunca `KEYCODE_BACK`).
  - No encerramento limpo do Esfera (`RunEvent::ExitRequested` / `Exit`), restaura `screen_off_timeout` original e executa `svc power stayon false` nos aparelhos online.
  - Em `CampaignsTab.tsx`, ordena celulares da Régua Ao Vivo com `online` primeiro (ordem numérica natural: `4`, `10`, `12`), indicador verde visível e `offline` depois em grupo separado/esmaecido.
- **B (Descartada):** Apenas `svc power stayon true` — falha em celulares no Wi-Fi fora do carregador.
- **C (Descartada):** Toques periódicos (`input tap`) — arrisca clicar dentro do WhatsApp durante a digitação.

## Restrições
- Não tocar no `esfera_v3.exe` aberto em produção nem rodar `npm run tauri build` antes de o dono fechar o app.
- Nunca enviar `input tap`, nunca usar `wa.me`/links, sem `git push`, sem PII.
- Implementar e validar em worktree isolado (`quahog`, branch `vicenzzopalma/tela-sempre-ligada` sobre `atualizacoes-2026-11-04` @ `f8840ba`).
