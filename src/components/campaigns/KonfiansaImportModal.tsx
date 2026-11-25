// Puxar do Konfiansa (Marcela): carteira da cobradora direto para a fila da campanha.
// O backend (konfiansa_fast.rs) já tira Acordo, Aguardando Retorno do Credor, pagos/encerrados,
// opt-out e (opcional) quem está em conversa na Marcela (VPS). Aqui os filtros são só no cliente,
// sem nova consulta: faixa de atraso, situação e busca.
import { type ReactNode, useEffect, useMemo, useRef, useState } from "react";
import { AlertCircle, Database, RefreshCw, Search, Upload, Zap } from "lucide-react";
import Modal from "../ui/Modal";
import Button from "../ui/Button";
import Toggle from "../ui/Toggle";
import { SegmentedControl } from "../ui/Tabs";
import { api } from "../../tauri";
import { useAuth } from "../../context/AuthContext";
import type { Campaign, Contact } from "../../types";

export interface KonfiansaContact {
  phone: string;
  name: string;
  document: string;
  extraFields: Record<string, string>;
}

export interface KonfiansaPortfolioItem {
  cod_processo: number;
  situacao_codigo: number;
  situacao_nome: string;
  credor_codigo: number;
  empresa: string;
  cnpj_cpf: string;
  telefone: string | null;
  todos_telefones: string[];
  telefones_optout: number;
  dias_atraso_max: number;
  qtd_titulos_abertos: number;
  titulos_texto: string;
  vencimento_mais_antigo: string;
  motivo_exclusao: string | null;
  contato: KonfiansaContact | null;
}

export interface KonfiansaPortfolioStats {
  total_processos: number;
  elegiveis: number;
  excluidos_acordo: number;
  excluidos_aguardando_credor: number;
  excluidos_situacao: number;
  excluidos_pago_recente: number;
  excluidos_fora_da_faixa: number;
  excluidos_sem_telefone: number;
  excluidos_optout: number;
  excluidos_vps: number;
  excluidos_telefone_repetido: number;
  vps_consultada: boolean;
  vps_erro: string | null;
}

export interface KonfiansaPortfolioResult {
  items: KonfiansaPortfolioItem[];
  stats: KonfiansaPortfolioStats;
  latency_ms: number;
  query_ms: number;
  cached: boolean;
  cache_age_ms: number;
  modo: string;
  hoje: string;
  situacoes_disponiveis: { codigo: number; nome: string; quantidade: number; bloqueada: boolean }[];
}

export interface KonfiansaImportSummary {
  imported: number;
  alreadyInCampaign: number;
}

type Faixa = "all" | "1-14" | "15-29" | "30+";
const FAIXAS: { id: Faixa; label: string }[] = [
  { id: "all", label: "Todos" },
  { id: "1-14", label: "1–14 dias" },
  { id: "15-29", label: "15–29 dias" },
  { id: "30+", label: "30+ dias" },
];

const MOTIVO_LABEL: Record<string, string> = {
  acordo: "Acordo",
  aguardando_credor: "Aguardando Retorno do Credor",
  situacao_excluida: "Situação encerrada/excluída",
  sem_titulo_vencido: "Sem título vencido",
  pago_recente: "Pagamento recente (aguardando baixa)",
  fora_da_faixa: "Fora da faixa de atraso",
  sem_telefone: "Sem celular válido",
  optout: "Celulares em opt-out/sem WhatsApp",
  vps_conversa: "Em conversa na Marcela (VPS)",
  vps_indisponivel: "VPS sem resposta",
  telefone_repetido: "Mesmo celular de outro processo",
};

const nf = new Intl.NumberFormat("pt-BR");
const fmt = (n: number) => nf.format(n);

/** Mesma regra do backend (Database::opt_out_key): só dígitos, sem DDI 55 e sem o 9º dígito. */
function phoneKey(phone: string) {
  let d = phone.replace(/\D/g, "").replace(/^0+/, "");
  if ((d.length === 12 || d.length === 13) && d.startsWith("55")) d = d.slice(2);
  return d.length === 11 && d[2] === "9" ? d.slice(0, 2) + d.slice(3) : d;
}

function formatPhone(p: string) {
  const d = p.replace(/\D/g, "").replace(/^55/, "");
  return d.length === 11 ? `(${d.slice(0, 2)}) ${d.slice(2, 7)}-${d.slice(7)}` : p;
}

function inFaixa(dias: number, f: Faixa) {
  if (f === "1-14") return dias >= 1 && dias <= 14;
  if (f === "15-29") return dias >= 15 && dias <= 29;
  if (f === "30+") return dias >= 30;
  return true;
}

function plain(s: string) {
  return s.normalize("NFD").replace(/[̀-ͯ]/g, "").toLowerCase();
}

/** Botão "Puxar do Konfiansa (Marcela)" + modal. Só master e gestor veem (a carteira é inteira). */
export function KonfiansaImportButton({
  campaign,
  disabled,
  onImported,
  onDone,
}: {
  campaign: Campaign | null;
  disabled?: boolean;
  onImported: (summary: KonfiansaImportSummary) => void;
  /** Chamado depois de importar (ex.: fechar o modal de importação de planilha). */
  onDone?: () => void;
}) {
  const { user } = useAuth();
  const [open, setOpen] = useState(false);
  const warmed = useRef(false);
  const allowed = user?.role === "master" || user?.role === "gestor";
  // Abre a conexão quente assim que o botão aparece: o clique já encontra o Konfiansa conectado.
  useEffect(() => {
    if (!allowed || warmed.current) return;
    warmed.current = true;
    api("konfiansa_fast_warmup").catch(() => {});
  }, [allowed]);
  if (!allowed || !campaign) return null;
  return (
    <>
      <Button size="sm" variant="secondary" icon={<Database size={13} />} disabled={disabled} onClick={() => setOpen(true)}>
        Puxar do Konfiansa (Marcela)
      </Button>
      {open && (
        <KonfiansaImportModal
          isOpen
          campaign={campaign}
          onClose={() => setOpen(false)}
          onImported={(s) => {
            onImported(s);
            setOpen(false);
            onDone?.();
          }}
        />
      )}
    </>
  );
}

export default function KonfiansaImportModal({
  isOpen,
  onClose,
  campaign,
  onImported,
}: {
  isOpen: boolean;
  onClose: () => void;
  campaign: Campaign;
  onImported: (summary: KonfiansaImportSummary) => void;
}) {
  const [result, setResult] = useState<KonfiansaPortfolioResult | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [checkVps, setCheckVps] = useState(true);
  const [faixa, setFaixa] = useState<Faixa>("all");
  const [hiddenSit, setHiddenSit] = useState<Set<number>>(new Set());
  const [query, setQuery] = useState("");
  const [showExcluded, setShowExcluded] = useState(false);
  const [importing, setImporting] = useState(false);
  const [existing, setExisting] = useState<Contact[] | null>(null);
  const reqId = useRef(0);

  const load = async (force: boolean, vps = checkVps) => {
    const id = ++reqId.current;
    setLoading(true);
    setError("");
    try {
      const r = await api<KonfiansaPortfolioResult>("konfiansa_fast_fetch_portfolio", {
        cobradorCod: null,
        credorCod: null,
        excludeSituacoes: null,
        minDiasAtraso: null,
        maxDiasAtraso: null,
        checkVpsSuppression: vps,
        forceRefresh: force,
      });
      if (id === reqId.current) setResult(r);
    } catch (e) {
      if (id === reqId.current) setError(String(e));
    } finally {
      if (id === reqId.current) setLoading(false);
    }
  };

  useEffect(() => {
    if (!isOpen) return;
    load(false);
    let alive = true;
    api<Contact[]>("get_campaign_contacts", { campaignId: campaign.id })
      .then((l) => alive && setExisting(l))
      .catch((e) => alive && setError(`Não foi possível ler a fila atual da campanha: ${String(e)}`));
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, campaign.id]);

  const inCampaign = useMemo(() => new Set((existing ?? []).map((c) => phoneKey(c.phone))), [existing]);

  const view = useMemo(() => {
    const items = result?.items ?? [];
    const q = plain(query.trim());
    const passes = (i: KonfiansaPortfolioItem) =>
      inFaixa(i.dias_atraso_max, faixa) &&
      !hiddenSit.has(i.situacao_codigo) &&
      (!q || plain(i.empresa).includes(q) || String(i.cod_processo).includes(q) || i.cnpj_cpf.replace(/\D/g, "").includes(q.replace(/\D/g, "") || "\u0000"));
    const eligible = items.filter((i) => !i.motivo_exclusao && i.contato && passes(i));
    const toImport = eligible.filter((i) => !inCampaign.has(phoneKey(i.contato!.phone)));
    const excluded = items.filter((i) => i.motivo_exclusao && passes(i));
    return { eligible, toImport, excluded, alreadyIn: eligible.length - toImport.length };
  }, [result, faixa, hiddenSit, query, inCampaign]);

  const running = campaign.status === "running";
  const canImport = !running && !loading && !importing && existing !== null && view.toImport.length > 0;

  const doImport = async () => {
    if (!canImport) return;
    setImporting(true);
    setError("");
    try {
      // A importação troca os pendentes pela lista enviada: os pendentes atuais vão junto (somar à fila).
      const current = await api<Contact[]>("get_campaign_contacts", { campaignId: campaign.id });
      const fresh = view.toImport.map((i) => i.contato!);
      const freshKeys = new Set(fresh.map((c) => phoneKey(c.phone)));
      const kept = current.filter((c) => c.status === "pending" && !freshKeys.has(phoneKey(c.phone)));
      const contacts: [string, string][] = [...kept.map((c) => [c.contactName || c.name || "", c.phone] as [string, string]), ...fresh.map((c) => [c.name, c.phone] as [string, string])];
      const documents = [...kept.map(() => ""), ...fresh.map((c) => c.document)];
      const extraFields = [...kept.map((c) => c.extraFields ?? {}), ...fresh.map((c) => c.extraFields)];
      await api("import_campaign_contacts", { campaignId: campaign.id, contacts, documents, extraFields });
      onImported({ imported: fresh.length, alreadyInCampaign: view.alreadyIn });
    } catch (e) {
      setError(String(e));
    } finally {
      setImporting(false);
    }
  };

  const st = result?.stats;
  const latencia = result ? (result.cached ? `em cache (${Math.round(result.cache_age_ms / 1000)} s) · ${fmt(result.latency_ms)} ms` : `${fmt(result.latency_ms)} ms`) : "";
  const situacoes = result?.situacoes_disponiveis ?? [];

  return (
    <Modal
      isOpen={isOpen}
      onClose={() => !importing && onClose()}
      title="Puxar do Konfiansa (Marcela)"
      description={`Campanha: ${campaign.name} · fora de Acordo e de Aguardando Retorno do Credor`}
      size="xl"
      footer={
        <div className="flex w-full flex-col-reverse gap-2 sm:flex-row sm:items-center sm:justify-between">
          <p className="min-w-0 text-[0.75rem] text-tertiary">
            {view.alreadyIn > 0 && `${fmt(view.alreadyIn)} já ${view.alreadyIn === 1 ? "está" : "estão"} na campanha e não ${view.alreadyIn === 1 ? "entra" : "entram"} de novo. `}
            Os pendentes atuais continuam na fila.
          </p>
          <div className="flex shrink-0 items-center justify-end gap-2">
            <Button variant="secondary" onClick={onClose} disabled={importing}>
              Cancelar
            </Button>
            <Button onClick={doImport} disabled={!canImport} loading={importing} icon={<Upload size={14} />}>
              {`Importar ${fmt(view.toImport.length)} ${view.toImport.length === 1 ? "contato" : "contatos"} para campanha`}
            </Button>
          </div>
        </div>
      }
    >
      <div className="space-y-4">
        {running && (
          <Alert tone="warning" title="Pause a campanha para importar">
            A fila não pode mudar enquanto as mensagens estão saindo.
          </Alert>
        )}
        {error && <Alert title="Falha ao puxar do Konfiansa">{error}</Alert>}
        {st?.vps_erro && (
          <Alert tone="warning" title="VPS sem resposta: ninguém entra com a supressão ligada">
            {st.vps_erro} Tente de novo ou desligue a supressão da VPS conscientemente.
          </Alert>
        )}

        <div className="flex flex-wrap items-center gap-x-4 gap-y-2 rounded-lg border border-border px-3.5 py-2.5 text-[0.8125rem]">
          <span className="inline-flex items-center gap-1.5 text-secondary">
            <Zap size={14} className="text-[var(--color-accent)]" />
            {loading ? "Consultando o Konfiansa…" : result ? latencia : "—"}
          </span>
          {result && !loading && (
            <span className="text-tertiary">
              consulta {fmt(result.query_ms)} ms · ponte {result.modo} · {result.hoje}
            </span>
          )}
          <span className="flex-1" />
          <Button size="sm" variant="secondary" icon={<RefreshCw size={13} />} loading={loading} onClick={() => load(true)}>
            Atualizar agora
          </Button>
        </div>

        {st && (
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
            <Stat label="Puxados" value={st.total_processos} />
            <Stat label="Prontos para importar" value={st.elegiveis} strong />
            <Stat label="Fora: Acordo" value={st.excluidos_acordo} />
            <Stat label="Fora: Aguardando credor" value={st.excluidos_aguardando_credor} />
            <Stat label="Fora: sem telefone" value={st.excluidos_sem_telefone + st.excluidos_optout} />
            <Stat label="Fora: VPS" value={st.excluidos_vps} />
            <Stat label="Fora: pago recente" value={st.excluidos_pago_recente} />
            <Stat label="Fora: repetidos/outros" value={st.excluidos_telefone_repetido + st.excluidos_situacao + st.excluidos_fora_da_faixa} />
          </div>
        )}

        <div className="space-y-3">
          <div className="flex flex-wrap items-center gap-3">
            <SegmentedControl<Faixa> value={faixa} onChange={setFaixa} items={FAIXAS} />
            <label className="relative min-w-[12rem] flex-1">
              <Search size={13} className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-tertiary" />
              <input
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                placeholder="Buscar empresa, processo ou CNPJ"
                className="w-full rounded-lg border border-border bg-transparent py-1.5 pl-8 pr-2 text-[0.8125rem] text-primary outline-none focus:border-[var(--color-accent)]"
              />
            </label>
          </div>
          <Toggle
            checked={checkVps}
            onChange={(v) => {
              setCheckVps(v);
              load(false, v);
            }}
            size="sm"
            label="Excluir quem está em conversa ativa/arquivada na Marcela (VPS)"
          />
          {situacoes.length > 0 && (
            <div className="flex flex-wrap gap-1.5">
              {situacoes.map((s) => {
                const off = s.bloqueada || hiddenSit.has(s.codigo);
                return (
                  <button
                    key={s.codigo}
                    type="button"
                    disabled={s.bloqueada}
                    title={s.bloqueada ? "Sempre fora (regra do dono)" : off ? "Clique para incluir" : "Clique para excluir"}
                    onClick={() =>
                      setHiddenSit((prev) => {
                        const n = new Set(prev);
                        if (n.has(s.codigo)) n.delete(s.codigo);
                        else n.add(s.codigo);
                        return n;
                      })
                    }
                    className={`rounded-full border px-2.5 py-0.5 text-[0.75rem] transition-colors ${
                      off ? "border-border text-tertiary line-through" : "border-[var(--color-accent)] text-primary"
                    } ${s.bloqueada ? "cursor-not-allowed opacity-60" : "cursor-pointer hover:bg-hover"}`}
                  >
                    {s.codigo} · {s.nome} ({fmt(s.quantidade)})
                  </button>
                );
              })}
            </div>
          )}
        </div>

        <div className="flex items-center justify-between text-[0.8125rem]">
          <span className="text-secondary">
            {showExcluded ? `${fmt(view.excluded.length)} fora da campanha` : `${fmt(view.eligible.length)} no filtro`}
          </span>
          <Toggle checked={showExcluded} onChange={setShowExcluded} size="sm" label="Ver quem ficou de fora" />
        </div>

        <div className="overflow-x-auto rounded-lg border border-border">
          <table className="w-full text-left text-[0.75rem]">
            <thead className="bg-[var(--color-bg-secondary)] text-tertiary">
              <tr>
                <th className="px-2.5 py-1.5 font-medium">Processo</th>
                <th className="px-2.5 py-1.5 font-medium">Empresa</th>
                <th className="px-2.5 py-1.5 font-medium">Situação</th>
                <th className="px-2.5 py-1.5 font-medium text-right">Atraso</th>
                <th className="px-2.5 py-1.5 font-medium text-right">Títulos</th>
                <th className="px-2.5 py-1.5 font-medium">{showExcluded ? "Motivo" : "Celular"}</th>
              </tr>
            </thead>
            <tbody>
              {(showExcluded ? view.excluded : view.eligible).slice(0, 300).map((i) => (
                <tr key={i.cod_processo} className="border-t border-border align-top">
                  <td className="px-2.5 py-1.5 tabular-nums text-secondary">{i.cod_processo}</td>
                  <td className="px-2.5 py-1.5">
                    <p className="text-primary">{i.empresa}</p>
                    <p className="text-tertiary">{i.cnpj_cpf}</p>
                  </td>
                  <td className="px-2.5 py-1.5 text-secondary">{i.situacao_nome}</td>
                  <td className="px-2.5 py-1.5 text-right tabular-nums">{i.dias_atraso_max} d</td>
                  <td className="px-2.5 py-1.5 text-right tabular-nums" title={i.titulos_texto}>
                    {i.qtd_titulos_abertos}
                  </td>
                  <td className="px-2.5 py-1.5 text-secondary">
                    {showExcluded ? (
                      MOTIVO_LABEL[i.motivo_exclusao ?? ""] ?? i.motivo_exclusao
                    ) : (
                      <>
                        {formatPhone(i.telefone ?? "")}
                        {i.telefones_optout > 0 && <span className="ml-1 text-amber-600 dark:text-amber-300">({i.telefones_optout} em opt-out)</span>}
                        {existing && i.contato && inCampaign.has(phoneKey(i.contato.phone)) && <span className="ml-1 text-tertiary">· já na campanha</span>}
                      </>
                    )}
                  </td>
                </tr>
              ))}
              {!loading && (showExcluded ? view.excluded : view.eligible).length === 0 && (
                <tr>
                  <td colSpan={6} className="px-2.5 py-6 text-center text-tertiary">
                    {result ? "Ninguém neste filtro." : "Sem dados ainda."}
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
        {(showExcluded ? view.excluded : view.eligible).length > 300 && (
          <p className="text-[0.75rem] text-tertiary">Mostrando 300 linhas; a importação leva todos os {fmt(view.toImport.length)} do filtro.</p>
        )}
        <p className="text-[0.75rem] text-tertiary">
          Colunas criadas em cada contato para o corpo da mensagem: [EMPRESA], [CNPJ], [PROCESSO], [TITULOS], [VENCIMENTO], [DIAS ATRASO], [SITUACAO].
        </p>
      </div>
    </Modal>
  );
}

function Stat({ label, value, strong }: { label: string; value: number; strong?: boolean }) {
  return (
    <div className="rounded-lg border border-border px-3 py-2">
      <p className="text-[0.6875rem] text-tertiary">{label}</p>
      <p className={`tabular-nums ${strong ? "text-[1rem] font-semibold text-primary" : "text-[0.9375rem] text-secondary"}`}>{fmt(value)}</p>
    </div>
  );
}

function Alert({ tone = "danger", title, children }: { tone?: "danger" | "warning"; title: string; children?: ReactNode }) {
  const cls = tone === "danger" ? "border-red-500/25 bg-red-500/[0.07] text-red-500 dark:text-red-300" : "border-amber-500/25 bg-amber-500/[0.07] text-amber-600 dark:text-amber-300";
  return (
    <div role={tone === "danger" ? "alert" : "status"} className={`flex items-start gap-3 rounded-lg border px-3.5 py-3 text-[0.8125rem] ${cls}`}>
      <AlertCircle size={15} className="mt-0.5 shrink-0" />
      <div className="min-w-0 flex-1">
        <p className="font-medium">{title}</p>
        {children && <div className="mt-0.5 text-secondary">{children}</div>}
      </div>
    </div>
  );
}
