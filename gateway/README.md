# Esfera v3 — Gateway Transparente (`esfera-gateway`)

Serviço leve de roteamento por IP de aparelho (`sing-box` + micro API HTTP), projetado para isolar e rotacionar o IP público de saída (padrão: a cada 5 envios confirmados) mantendo **ADB Wi-Fi (`:5555`) e USB** sempre ativos e cobrindo **WhatsApp Normal, Business e Dual App (`--user`)** sem root.

## Endpoints HTTP (`X-Gateway-Token`)

| Método | Rota | Descrição |
|---|---|---|
| `GET` | `/health` | Estado do gateway, modo, contagem de rotas e `sing-box` |
| `GET` | `/routes` | Lista rotas ativas com credenciais redigidas |
| `GET` | `/routes/<ip>` | Consulta rota de um aparelho específico |
| `PUT` | `/routes/<ip>` | Cria/atualiza upstream (`socks5://` ou `http://`) e limpa fluxos externos (`flushExternal`) |
| `POST` | `/routes/<ip>/rotate` | Dispara webhook de rotação 4G (se houver) e limpa apenas conexões externas |
| `DELETE` | `/routes/<ip>` | Remove a rota do aparelho |

## Modos de implantação

1. **VPS Linux (`setup-vps-gateway.sh`):**
   - Sobe `esfera-gateway.service` com TLS (`https://187.77.243.224:8787`), `sing-box` e `conntrack`.
   - Token gerado apenas no servidor em `/etc/esfera-gateway.env`.
2. **LAN Windows (`setup-lan-windows.ps1`):**
   - Bind explícito no IP da máquina (`192.168.1.181:8787`, nunca `0.0.0.0`), firewall restrito a `192.168.1.0/24`, executando Python + `sing-box.exe`.
   - Token gerado apenas no servidor em `C:\ProgramData\esfera-gateway\gateway.env`.
3. **LAN Linux / OpenWrt (`setup-lan-gateway.sh` + `nftables-tproxy.nft`):**
   - Para mini-PC Linux ou roteador OpenWrt atuando como gateway padrão do Wi-Fi da farm, com bypass RFC1918 nativo e kill-switch de encaminhamento externo.
