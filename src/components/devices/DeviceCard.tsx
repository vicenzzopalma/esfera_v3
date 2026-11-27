// Card e linha de aparelho: nome em destaque, status, bateria, chip, serial discreto,
// ações primárias visíveis e secundárias em menu.
// Os callbacks recebem o aparelho: o pai passa funções estáveis e o memo evita
// redesenhar todos os cards a cada clique ou atualização.
import { memo, useState } from "react";
import type { Device, DevicePermissionRequest, DeviceRuntimeHealth } from "../../types";
import { getConnectionOrigin } from "../../types";
import Button from "../ui/Button";
import Badge from "../ui/Badge";
import { Monitor, Camera, Zap, Copy, Check, Info, Settings2, Bell, User, Hand, CardSim, Plug, ChevronRight, Globe, RefreshCw, Package, Sun, SunDim, SpellCheck } from "lucide-react";
import { RowMenu } from "./RowMenu";
import {
  isOnlineStatus,
  StatusDot,
  BatteryMeter,
  ORIGIN_LABEL,
  sectorLabel,
  deviceDisplayName,
  chipSummary,
  formatPhone,
  crmStatusTone,
  whatsappStatusView,
  crmLastSeenText,
  type DeviceChip,
  type CrmChip,
} from "./deviceUi";
import type { ConfigTab } from "./DeviceConfigModal";
import { useAuth } from "../../context/AuthContext";
import { api } from "../../tauri";
import { toast } from "../ui/ToastContainer";

export interface AgentUpdateStatus {
  deviceId: string;
  companyId: number;
  versionCode: number | null;
  versionName: string;
  expectedCode: number;
  status: string;
  detail: string;
  /** Estado real do serviço de acessibilidade lido do aparelho: "ok", "caido",
   *  "ligando", "missing" ou "unknown". "caido" = o sistema derrubou o serviço e
   *  o aparelho não digita, mesmo aparecendo online e com o agente em dia. */
  accessibility?: string;
}

export interface DeviceNetworkSummary {
  deviceId: number;
  mode: string;
  status: string;
  pauseReason: string;
  lastEgressIp: string;
  lastEgressResult: string;
  batchConfirmed: number;
  batchTarget: number;
  rotating?: boolean;
}

export interface DeviceItemProps {
  device: Device;
  agentStatus?: AgentUpdateStatus;
  runtimeHealth?: DeviceRuntimeHealth;
  /** Atualização manual do APK em andamento neste aparelho (clique no card ou "em todos"). */
  updatingAgent?: boolean;
  onForceUpdateAgent?: (device: Device) => void;
  networkSummary?: DeviceNetworkSummary;
  activeUserDisplayName?: string;
  pendingRequest?: DevicePermissionRequest;
  chips?: DeviceChip[];
  crmChips?: CrmChip[];
  linking?: boolean;
  isSelected: boolean;
  onApproveRequest: (requestId: number) => void;
  onRejectRequest: (requestId: number) => void;
  onToggleSelect: (device: Device) => void;
  onOpenMirror: (device: Device) => void;
  onOpenConfig: (device: Device, tab?: ConfigTab) => void;
  onOpenRegion: (device: Device) => void;
  onForceWireless: (device: Device) => void;
  onForceConnect: (device: Device) => void;
  onOpenDiagnostic: (device: Device) => void;
}

const checkboxCls = "h-4 w-4 shrink-0 rounded border-border-strong bg-secondary accent-[var(--color-accent)] cursor-pointer";

// Compara o que o card mostra. A lista volta do backend a cada 7 s com "último sinal"
// novo e status do agente recriado; sem isto, todos os cards redesenhavam sempre.
function sameShallow<T extends object>(a: T | undefined, b: T | undefined, ignore: string[] = []) {
  if (a === b) return true;
  if (!a || !b) return false;
  const ka = Object.keys(a).filter((k) => !ignore.includes(k));
  const kb = Object.keys(b).filter((k) => !ignore.includes(k));
  if (ka.length !== kb.length) return false;
  return kb.every((k) => (a as Record<string, unknown>)[k] === (b as Record<string, unknown>)[k]);
}

function itemPropsEqual(a: DeviceItemProps, b: DeviceItemProps) {
  const keys = new Set([...Object.keys(a), ...Object.keys(b)] as (keyof DeviceItemProps)[]);
  for (const k of keys) {
    if (k === "device") {
      if (!sameShallow(a.device, b.device, ["lastSeenUtc", "lastSeen"])) return false;
    } else if (k === "agentStatus") {
      if (!sameShallow(a.agentStatus, b.agentStatus)) return false;
    } else if (k === "runtimeHealth") {
      if (!sameShallow(a.runtimeHealth, b.runtimeHealth, ["agentCheckedAt"])) return false;
    } else if (k === "networkSummary") {
      if (!sameShallow(a.networkSummary, b.networkSummary)) return false;
    } else if (k === "pendingRequest") {
      if (a.pendingRequest?.requestId !== b.pendingRequest?.requestId) return false;
    } else if (a[k] !== b[k]) {
      return false;
    }
  }
  return true;
}

function useDeviceInfo(device: Device) {
  const isWireless =
    (device.serial && device.serial.includes(":")) || (device.currentAdbAddress && device.currentAdbAddress.includes(":"));
  const isUsbOnly = device.status === "online" && !isWireless && !device.viaTunnel;
  const origin = getConnectionOrigin(device);
  const displayName = deviceDisplayName(device);
  const model =
    device.model && device.model !== "Smartphone" && device.model !== "Android"
      ? device.model
      : device.brand && device.brand !== "Android"
      ? device.brand
      : "Android";
  const address = device.currentAdbAddress || device.ip || device.serial;
  // "offline" aqui é tudo que não está online: o botão de conectar também serve
  // para 'degraded' e 'connecting', onde o ADB costuma ter caído sem aviso.
  const isOffline = device.status !== "online";
  return { isUsbOnly, isOffline, origin, displayName, model, address };
}

function menuItems(p: DeviceItemProps, isUsbOnly: boolean, isOffline = false) {
  const d = p.device;
  return [
    { label: "Detalhes e identidade", icon: <Info size={14} />, onClick: () => p.onOpenDiagnostic(d) },
    // Na linha offline o botão visível passa a ser "Conectar"; espelhar continua aqui.
    { label: "Espelhar tela", icon: <Monitor size={14} />, onClick: () => p.onOpenMirror(d), hidden: !isOffline },
    { label: "Configurações", icon: <Settings2 size={14} />, onClick: () => p.onOpenConfig(d) },
    { label: "Chips no VERITAS", icon: <CardSim size={14} />, onClick: () => p.onOpenConfig(d, "chip") },
    { label: "Câmera virtual", icon: <Camera size={14} />, onClick: () => p.onOpenRegion(d) },
    // Fica sempre à mão: status online no banco não garante transporte ADB vivo.
    { label: "Forçar conexão ADB", icon: <Plug size={14} />, onClick: () => p.onForceConnect(d), disabled: p.linking },
    { label: "Ativar Wi-Fi", icon: <Zap size={14} />, onClick: () => p.onForceWireless(d), hidden: !isUsbOnly, disabled: p.linking },
  ];
}

function CopyId({ id }: { id: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      title="Copiar identificador"
      aria-label="Copiar identificador do aparelho"
      onClick={(e) => {
        e.stopPropagation();
        navigator.clipboard
          .writeText(id)
          .then(() => {
            setCopied(true);
            setTimeout(() => setCopied(false), 1500);
          })
          .catch(() => {
            /* área de transferência indisponível */
          });
      }}
      className="inline-flex min-w-0 items-center gap-1 text-tertiary hover:text-primary transition-colors cursor-pointer"
    >
      <span className="truncate font-mono text-[0.6875rem]">{id}</span>
      {copied ? <Check size={11} className="shrink-0 text-emerald-500" /> : <Copy size={11} className="shrink-0" />}
    </button>
  );
}

// Traduz o status técnico do monitor do agente para o operador. O texto original
// continua disponível na dica (title) para o suporte.
export function describeAgent(status?: AgentUpdateStatus): { text: string; tone: "muted" | "warning" | "danger"; technical?: string } {
  if (!status) return { text: "Agente: aguardando verificação", tone: "muted" };
  const hasVersion = status.versionCode != null;
  const version = hasVersion ? ` (versão ${status.versionName || status.versionCode})` : "";
  const detail = String(status.detail || "");
  const d = detail.toLowerCase();
  // Vem antes do status: um aparelho com o agente "em dia" e o serviço derrubado
  // pelo sistema aparece online e não digita nada. Era esse o caso que passava
  // despercebido até o disparo abrir conversa atrás de conversa sem escrever.
  if (status.accessibility === "caido") {
    return {
      text: "O sistema deste aparelho derrubou a acessibilidade do agente: ele não digita. O Esfera religa sozinho na próxima verificação; se insistir, ligue a inicialização automática do Esfera Agent nas permissões do aparelho.",
      tone: "danger",
      technical: detail,
    };
  }
  switch (status.status) {
    case "current":
      if (d.includes("religou")) {
        return { text: "A acessibilidade do agente tinha caído e o Esfera religou. Se repetir, ligue a inicialização automática do Esfera Agent nas permissões do aparelho.", tone: "warning", technical: detail };
      }
      return { text: `Agente em dia${version}`, tone: "muted", technical: detail };
    case "updating":
      return { text: "Atualizando o agente…", tone: "muted" };
    case "checking":
      return { text: "Verificando o agente…", tone: "muted" };
    case "waiting":
      return { text: "Agente: aguardando o aparelho terminar o envio", tone: "muted" };
    case "error":
      if (d.includes("notifica")) {
        return {
          text: "Leitura de notificações indisponível neste aparelho (comum no Android Go). Os envios continuam; respostas e pedidos de SAIR recebidos nele não são lidos automaticamente.",
          tone: "warning",
          technical: detail,
        };
      }
      if (d.includes("acessibilidade")) {
        return {
          text: "Acessibilidade do agente não confirmada: a digitação automática pode falhar. Provisione de novo ou ative o Esfera Agent em Acessibilidade no aparelho.",
          tone: "danger",
          technical: detail,
        };
      }
      if (d.includes("serviço não iniciou")) {
        return { text: "O serviço do agente não iniciou. Use Provisionar em Configurações > Sistema.", tone: "danger", technical: detail };
      }
      if (d.includes("não foi possível verificar") || d.includes("falha ao verificar")) {
        return { text: "Não foi possível verificar o agente agora: o aparelho não respondeu.", tone: "warning", technical: detail };
      }
      if (d.includes("túnel")) {
        return { text: "Atualização automática indisponível pelo túnel: conecte o aparelho por USB ou Wi-Fi para atualizar o agente.", tone: "warning", technical: detail };
      }
      if (d.includes("falha ao instalar") || d.includes("falha ao atualizar") || d.includes("versão instalada não corresponde")) {
        return {
          text: "A atualização do agente falhou. O Esfera tenta de novo sozinho; se continuar, use Reinstalar em Configurações > Sistema.",
          tone: "danger",
          technical: detail,
        };
      }
      return { text: `Agente: ${detail || "erro na última verificação"}`, tone: "danger", technical: detail };
    default:
      return { text: detail ? `Agente: ${detail}` : "Agente: sem informação", tone: "muted", technical: detail };
  }
}

const AGENT_TONE = {
  muted: "text-tertiary",
  warning: "text-amber-700 dark:text-amber-400",
  danger: "text-red-600 dark:text-red-400",
};

function AgentStatus({ status }: { status?: AgentUpdateStatus }) {
  const view = describeAgent(status);
  return (
    <p className={`break-words text-[0.6875rem] leading-snug ${AGENT_TONE[view.tone]}`} title={view.technical || undefined} role={view.tone === "muted" ? undefined : "status"}>
      {view.text}
    </p>
  );
}

// ---------- Versão do APK do agente e tela ligada (visíveis sem abrir modal) ----------

function formatHour(iso: string | null | undefined) {
  if (!iso) return "";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? "" : d.toLocaleTimeString("pt-BR", { hour: "2-digit", minute: "2-digit" });
}

export function describeScreenTimeout(ms: number | null | undefined) {
  if (ms == null) return "tempo de tela desconhecido";
  if (ms >= 2_000_000_000) return "Stay-on + sem apagar";
  const min = Math.round(ms / 60000);
  return min >= 60 ? `Stay-on + ${Math.round(min / 60)}h` : `Stay-on + ${min} min`;
}

/** Versão a mostrar: nome lido do aparelho ou, sem ele, o código. */
function agentVersionLabel(h: DeviceRuntimeHealth) {
  if (h.agentVersionCode == null) return null;
  return h.agentVersionName ? `v${h.agentVersionName}` : `código ${h.agentVersionCode}`;
}

export function AgentVersionBadge({
  device,
  health,
  updating,
  onUpdate,
}: {
  device: Device;
  health?: DeviceRuntimeHealth;
  updating?: boolean;
  onUpdate?: (device: Device) => void;
}) {
  if (!health || !health.agentCheckedAt) {
    if (!isOnlineStatus(device.status)) return null;
    return (
      <Badge variant="neutral" title="O Esfera ainda não leu a versão do agente neste aparelho">
        <Package size={11} /> APK verificando…
      </Badge>
    );
  }
  const busy = updating || health.agentUpdating;
  const label = agentVersionLabel(health);
  const bundled = `v${health.bundledAgentVersionName}`;
  if (!health.agentNeedsUpdate && !busy) {
    return (
      <Badge variant="success" dot title={`Agente em dia (${bundled}, código ${health.bundledAgentVersionCode})`}>
        APK {label}
      </Badge>
    );
  }
  const tip = busy
    ? `Instalando o APK ${bundled} no aparelho…`
    : `${label ? `Instalado ${label} (código ${health.agentVersionCode})` : "Agente não instalado"}; o Esfera traz ${bundled} (código ${health.bundledAgentVersionCode}).${
        health.agentLastError ? ` Último erro: ${health.agentLastError}` : ""
      }`;
  return (
    <span className="inline-flex max-w-full flex-wrap items-center gap-1.5">
      <Badge variant={label ? "warning" : "danger"} dot pulse={!busy} title={tip}>
        {busy ? "Atualizando APK…" : label ? `APK ${label} (atualizar)` : "Sem APK"}
      </Badge>
      {onUpdate && isOnlineStatus(device.status) && (
        <Button
          variant="secondary"
          size="sm"
          onClick={() => onUpdate(device)}
          loading={busy}
          disabled={busy}
          icon={<RefreshCw size={11} />}
          title={`Instala agora o APK ${bundled} neste aparelho`}
        >
          {busy ? "Atualizando..." : "Atualizar APK"}
        </Button>
      )}
    </span>
  );
}

export function ScreenAwakeBadge({ device, health }: { device: Device; health?: DeviceRuntimeHealth }) {
  if (device.status !== "online") return null;
  const hour = formatHour(health?.screenCheckedAt);
  if (health?.screenAwakeConfirmed) {
    return (
      <Badge variant="success" dot title={`${describeScreenTimeout(health.screenTimeoutMs)} · confirmado às ${hour}`}>
        <Sun size={11} /> Tela ligada
      </Badge>
    );
  }
  const tip = health?.screenCheckedAt
    ? `Última leitura às ${hour}: tela apagada ou tempo de tela ainda não aplicado (${describeScreenTimeout(health.screenTimeoutMs)}). O vigia tenta de novo a cada 45 s.`
    : "O vigia de tela ligada ainda não passou neste aparelho (a cada 45 s).";
  return (
    <Badge variant="warning" dot pulse title={tip}>
      <SunDim size={11} /> {health?.screenCheckedAt ? "Tela apagada" : "Verificando tela"}
    </Badge>
  );
}

// Correção ortográfica do teclado (regra do dono de 19/11). Só aparece quando falta algo:
// "pendente" = ligada e o ajuste pela tela espera o aparelho ficar livre e fora do WhatsApp.
export function SpellCheckBadge({ device, health }: { device: Device; health?: DeviceRuntimeHealth }) {
  if (device.status !== "online" || !health?.spellState || health.spellState === "ok") return null;
  const hour = formatHour(health.spellCheckedAt);
  const pending = health.spellState === "pendente";
  return (
    <Badge variant="warning" dot pulse={pending} title={`${health.spellDetail ?? ""} · lido às ${hour}`}>
      <SpellCheck size={11} /> {pending ? "Corretor pendente" : "Corretor sem leitura"}
    </Badge>
  );
}

// Gaveta com os chips que o CRM de celulares do VERITAS tem para este aparelho.
// Fechada mostra só a contagem; os números aparecem ao clicar. É só leitura.
function CrmChips({ chips, compact = false }: { chips?: CrmChip[]; compact?: boolean }) {
  if (!chips || chips.length === 0) return null;
  return (
    <details className="group rounded-lg border border-border bg-secondary/40 px-2.5 py-1.5">
      <summary className="flex cursor-pointer list-none items-center gap-1.5 text-[0.6875rem] font-medium text-tertiary select-none [&::-webkit-details-marker]:hidden">
        <ChevronRight size={12} className="shrink-0 transition-transform group-open:rotate-90" />
        <CardSim size={12} className="shrink-0" />
        {chips.length === 1 ? "1 chip no VERITAS" : `${chips.length} chips no VERITAS`}
      </summary>
      <div className="mt-1.5 space-y-1">
      {chips.map((c) => {
        const wa = whatsappStatusView(c.whatsappStatus);
        return (
          <div key={c.id} className="flex flex-wrap items-center gap-x-1.5 gap-y-1" title={`${c.name || "sem nome"} · ${c.status}. ${wa.detail} (${crmLastSeenText(c.whatsappLastSeen)})`}>
            <span className="font-mono text-[0.75rem] text-secondary">{formatPhone(c.phone)}</span>
            <Badge variant={crmStatusTone(c.status)} dot>
              {c.status || "sem status"}
            </Badge>
            {!compact && (
              <Badge variant={wa.tone} dot>
                {wa.label}
              </Badge>
            )}
          </div>
        );
      })}
      </div>
    </details>
  );
}

// compact: só a etiqueta (o número fica na dica), para a tabela não alargar.
function ChipBadge({ chips, onOpen, compact = false }: { chips?: DeviceChip[]; onOpen: () => void; compact?: boolean }) {
  const s = chipSummary(chips);
  if (!s) return null;
  const tip = `${s.phone ? `${s.phone}. ` : ""}${s.title} Clique para abrir.`;
  return (
    <button type="button" onClick={onOpen} title={tip} className="inline-flex max-w-full items-center gap-1.5 rounded-md cursor-pointer focus-visible:outline-2 focus-visible:outline-[var(--color-accent)]">
      <Badge variant={s.tone} dot>
        {s.label}
      </Badge>
      {!compact && s.phone && <span className="truncate font-mono text-[0.6875rem] text-secondary">{s.phone}</span>}
    </button>
  );
}

function TypingPause({ device, reason }: { device: Device; reason?: string | null }) {
  const { user } = useAuth();
  const [busy, setBusy] = useState(false);
  if (!reason) return null;
  const canCalibrate = device.status === "online" && reason.startsWith("pausado: digitação instável")
    && (user?.role === "master" || user?.role === "gestor");
  async function recalibrate() {
    setBusy(true);
    try {
      await api<void>("recalibrate_device_typing", { deviceId: device.id });
      toast.success("Digitação recalibrada", device.name);
    } catch (error) {
      toast.error("A calibração falhou", String(error));
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      <span className="text-xs text-amber-700 dark:text-amber-400">{reason}</span>
      {canCalibrate && (
        <button type="button" disabled={busy} onClick={() => void recalibrate()} className="text-xs font-medium underline disabled:opacity-50">
          {busy ? "Calibrando…" : "Recalibrar digitação"}
        </button>
      )}
    </div>
  );
}

export const DeviceCard = memo(function DeviceCard(props: DeviceItemProps) {
  const { device, activeUserDisplayName, pendingRequest, onApproveRequest, onRejectRequest, isSelected, onToggleSelect, onOpenMirror, linking } = props;
  const { isUsbOnly, isOffline, origin, displayName, model, address } = useDeviceInfo(device);
  const idText = device.esferaDeviceId || device.serial;

  return (
    <div
      className={`flex h-full flex-col gap-3 rounded-xl border bg-card p-4 transition-colors [content-visibility:auto] [contain-intrinsic-size:auto_15rem] ${
        isSelected ? "border-[var(--color-accent)] bg-[var(--color-accent-glow)]" : "border-border hover:border-border-strong"
      }`}
    >
      <div className="flex items-start gap-3">
        <input type="checkbox" checked={isSelected} onChange={() => onToggleSelect(device)} aria-label={`Selecionar ${displayName}`} className={`${checkboxCls} mt-1`} />
        <div className="min-w-0 flex-1">
          <h3 className="truncate text-sm font-semibold text-primary" title={displayName}>
            {displayName}
          </h3>
          <p className="truncate text-[0.75rem] text-secondary" title={model}>
            {model} · {sectorLabel(device.sector)}
          </p>
        </div>
        <RowMenu items={menuItems(props, isUsbOnly)} />
      </div>

      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <StatusDot status={device.status} />
        <BatteryMeter level={device.battery} />
        <Badge variant="neutral">{ORIGIN_LABEL[origin]}</Badge>
      </div>

      <div className="flex flex-wrap items-center gap-1.5">
        <AgentVersionBadge device={device} health={props.runtimeHealth} updating={props.updatingAgent} onUpdate={props.onForceUpdateAgent} />
        <ScreenAwakeBadge device={device} health={props.runtimeHealth} />
        <SpellCheckBadge device={device} health={props.runtimeHealth} />
      </div>
      <TypingPause device={device} reason={props.runtimeHealth?.typingPauseReason} />

      {device.status === "connecting" && (
        <p className="flex items-start gap-1.5 rounded-lg bg-amber-500/10 px-2.5 py-1.5 text-[0.75rem] text-amber-700 dark:text-amber-400">
          <Hand size={12} className="mt-0.5 shrink-0" />
          <span>Desbloqueie o aparelho e toque em Permitir na janela de depuração USB (marque "Sempre permitir").</span>
        </p>
      )}

      <ChipBadge chips={props.chips} onOpen={() => props.onOpenConfig(device, "chip")} />

      <CrmChips chips={props.crmChips} />

      <AgentStatus status={props.agentStatus} />

      {props.networkSummary && (
        <button
          type="button"
          onClick={() => props.onOpenConfig(device, "network")}
          title={props.networkSummary.pauseReason || `Modo ${props.networkSummary.mode} · ${props.networkSummary.batchConfirmed}/${props.networkSummary.batchTarget} envios até troca de IP`}
          className={`flex w-full items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5 text-left text-[0.75rem] transition-colors cursor-pointer ${
            props.networkSummary.rotating
              ? "border-sky-500/40 bg-sky-500/10 text-sky-600 dark:text-sky-400"
              : props.networkSummary.status !== "ativo"
              ? "border-red-500/40 bg-red-500/10 text-red-600 dark:text-red-400"
              : "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-400"
          }`}
        >
          <span className="flex min-w-0 items-center gap-1.5 truncate font-mono">
            {props.networkSummary.rotating ? (
              <RefreshCw size={12} className="shrink-0 animate-spin" />
            ) : (
              <Globe size={12} className="shrink-0" />
            )}
            <span className="truncate">
              {props.networkSummary.rotating
                ? "Trocando IP..."
                : props.networkSummary.status !== "ativo"
                ? "Rede pausada"
                : `IP ${props.networkSummary.lastEgressIp || "—"}`}
            </span>
          </span>
          <span className="shrink-0 font-mono text-[0.6875rem] font-semibold">
            {props.networkSummary.batchConfirmed}/{props.networkSummary.batchTarget}
          </span>
        </button>
      )}

      {activeUserDisplayName && (
        <div className="flex items-center gap-1.5 rounded-lg bg-emerald-500/10 px-2.5 py-1.5 text-[0.75rem] text-emerald-700 dark:text-emerald-400">
          <User size={12} className="shrink-0" />
          <span className="truncate">Em uso por {activeUserDisplayName}</span>
        </div>
      )}

      {pendingRequest && (
        <div className="space-y-2 rounded-lg border border-amber-500/30 bg-amber-500/10 p-2.5">
          <p className="flex items-center gap-1.5 text-[0.75rem] font-medium text-amber-700 dark:text-amber-400">
            <Bell size={12} className="shrink-0" />
            <span className="truncate">{pendingRequest.userDisplayName || pendingRequest.userName} pediu acesso</span>
          </p>
          {pendingRequest.requestedReason && <p className="truncate text-[0.75rem] text-secondary">"{pendingRequest.requestedReason}"</p>}
          <div className="grid grid-cols-2 gap-2">
            <Button size="sm" variant="success" onClick={() => onApproveRequest(pendingRequest.requestId)}>
              Aprovar
            </Button>
            <Button size="sm" variant="danger" onClick={() => onRejectRequest(pendingRequest.requestId)}>
              Recusar
            </Button>
          </div>
        </div>
      )}

      <div className="mt-auto space-y-3">
        <div className="flex items-center justify-between gap-2 border-t border-border pt-3">
          <CopyId id={idText} />
          {address !== idText && (
            <span className="truncate font-mono text-[0.6875rem] text-tertiary" title={address}>
              {address}
            </span>
          )}
        </div>
        {isUsbOnly ? (
          <Button
            variant="secondary"
            size="sm"
            className="w-full"
            onClick={() => props.onForceWireless(device)}
            loading={linking}
            icon={<Zap size={14} />}
            title="Liga o controle por Wi-Fi para usar o aparelho sem o cabo USB"
          >
            {linking ? "Ativando Wi-Fi…" : "Ativar Wi-Fi"}
          </Button>
        ) : isOffline ? (
          <div className="grid grid-cols-2 gap-2">
            <Button
              variant="primary"
              size="sm"
              onClick={() => props.onForceConnect(device)}
              loading={linking}
              icon={<Plug size={14} />}
              title="Tenta o ADB agora: túnel, cabo e os IPs conhecidos do aparelho"
            >
              {linking ? "Conectando…" : "Conectar"}
            </Button>
            <Button variant="secondary" size="sm" onClick={() => onOpenMirror(device)} icon={<Monitor size={14} />} title="Ver e controlar a tela do aparelho">
              Espelhar
            </Button>
          </div>
        ) : (
          <div className="grid grid-cols-2 gap-2">
            <Button variant="primary" size="sm" onClick={() => onOpenMirror(device)} icon={<Monitor size={14} />} title="Ver e controlar a tela do aparelho">
              Espelhar
            </Button>
            <Button variant="secondary" size="sm" onClick={() => props.onOpenRegion(device)} icon={<Camera size={14} />} title="Câmera virtual para leitura de QR Code">
              Câmera
            </Button>
          </div>
        )}
      </div>
    </div>
  );
}, itemPropsEqual);

// Linha para a visão em lista (densa).
export const DeviceRow = memo(function DeviceRow(props: DeviceItemProps) {
  const { device, activeUserDisplayName, isSelected, onToggleSelect, onOpenMirror, linking } = props;
  const { isUsbOnly, isOffline, origin, displayName, model, address } = useDeviceInfo(device);

  return (
    <tr className={`transition-colors hover:bg-hover ${isSelected ? "bg-[var(--color-accent-glow)]" : ""}`}>
      <td className="w-10 px-4 py-2.5">
        <input type="checkbox" checked={isSelected} onChange={() => onToggleSelect(device)} aria-label={`Selecionar ${displayName}`} className={checkboxCls} />
      </td>
      <td className="px-3 py-2.5">
        <p className="max-w-[16rem] truncate text-[0.8125rem] font-medium text-primary" title={displayName}>
          {displayName}
        </p>
        <p className="max-w-[16rem] truncate text-[0.75rem] text-secondary">{model}</p>
        <div className="max-w-[16rem]">
          <div className="my-1 flex flex-wrap items-center gap-1">
            <AgentVersionBadge device={device} health={props.runtimeHealth} updating={props.updatingAgent} onUpdate={props.onForceUpdateAgent} />
            <ScreenAwakeBadge device={device} health={props.runtimeHealth} />
            <SpellCheckBadge device={device} health={props.runtimeHealth} />
          </div>
          <TypingPause device={device} reason={props.runtimeHealth?.typingPauseReason} />
          <AgentStatus status={props.agentStatus} />

      {props.networkSummary && (
        <button
          type="button"
          onClick={() => props.onOpenConfig(device, "network")}
          title={props.networkSummary.pauseReason || `Modo ${props.networkSummary.mode} · ${props.networkSummary.batchConfirmed}/${props.networkSummary.batchTarget} envios até troca de IP`}
          className={`flex w-full items-center justify-between gap-2 rounded-lg border px-2.5 py-1.5 text-left text-[0.75rem] transition-colors cursor-pointer ${
            props.networkSummary.rotating
              ? "border-sky-500/40 bg-sky-500/10 text-sky-600 dark:text-sky-400"
              : props.networkSummary.status !== "ativo"
              ? "border-red-500/40 bg-red-500/10 text-red-600 dark:text-red-400"
              : "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-400"
          }`}
        >
          <span className="flex min-w-0 items-center gap-1.5 truncate font-mono">
            {props.networkSummary.rotating ? (
              <RefreshCw size={12} className="shrink-0 animate-spin" />
            ) : (
              <Globe size={12} className="shrink-0" />
            )}
            <span className="truncate">
              {props.networkSummary.rotating
                ? "Trocando IP..."
                : props.networkSummary.status !== "ativo"
                ? "Rede pausada"
                : `IP ${props.networkSummary.lastEgressIp || "—"}`}
            </span>
          </span>
          <span className="shrink-0 font-mono text-[0.6875rem] font-semibold">
            {props.networkSummary.batchConfirmed}/{props.networkSummary.batchTarget}
          </span>
        </button>
      )}
        </div>
      </td>
      <td className="px-3 py-2.5">
        <StatusDot status={device.status} />
        {activeUserDisplayName && <p className="max-w-[10rem] truncate text-[0.6875rem] text-tertiary">Em uso: {activeUserDisplayName}</p>}
        <div className="mt-1">
          <ChipBadge chips={props.chips} onOpen={() => props.onOpenConfig(device, "chip")} compact />
        </div>
        <div className="mt-1 max-w-[14rem]">
          <CrmChips chips={props.crmChips} compact />
        </div>
      </td>
      <td className="px-3 py-2.5">
        <BatteryMeter level={device.battery} />
      </td>
      <td className="px-3 py-2.5 text-[0.8125rem] text-secondary">{sectorLabel(device.sector)}</td>
      <td className="px-3 py-2.5">
        <p className="max-w-[14rem] truncate font-mono text-[0.75rem] text-secondary" title={address}>
          {address}
        </p>
        <p className="text-[0.6875rem] text-tertiary">{ORIGIN_LABEL[origin]}</p>
      </td>
      <td className="px-3 py-2.5">
        <div className="flex items-center justify-end gap-1">
          {isUsbOnly ? (
            <Button variant="secondary" size="sm" onClick={() => props.onForceWireless(device)} loading={linking} icon={<Zap size={13} />} title="Liga o controle por Wi-Fi para usar o aparelho sem o cabo USB">
              Ativar Wi-Fi
            </Button>
          ) : isOffline ? (
            <Button variant="primary" size="sm" onClick={() => props.onForceConnect(device)} loading={linking} icon={<Plug size={13} />} title="Tenta o ADB agora: túnel, cabo e os IPs conhecidos do aparelho">
              Conectar
            </Button>
          ) : (
            <Button variant="secondary" size="sm" onClick={() => onOpenMirror(device)} icon={<Monitor size={13} />}>
              Espelhar
            </Button>
          )}
          <RowMenu items={menuItems(props, isUsbOnly, isOffline)} />
        </div>
      </td>
    </tr>
  );
}, itemPropsEqual);
