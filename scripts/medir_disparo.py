"""Mede o disparo de uma campanha a partir do banco do Esfera (só leitura).

Uso: python -I scripts/medir_disparo.py <campanha> <inicio UTC 'AAAA-MM-DD HH:MM'> [fim UTC]

Mostra:
- etapas de cada envio (ESF_TypingEvent Stage='etapa', gravado desde 03/12): preparo, lista, busca_conversa,
  bolha1..N, fechar e total, em p50/p95;
- intervalo do fim de um envio à próxima reserva do mesmo aparelho, por resultado;
- envios por aparelho e por hora;
- minuto a minuto, quantos aparelhos estavam digitando ao mesmo tempo (descartes não contam).
"""
import collections
import datetime as dt
import os
import sqlite3
import sys


def pct(values, p):
    v = sorted(values)
    return v[min(len(v) - 1, int(round(p * (len(v) - 1))))] if v else None


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        return 2
    campaign, start = int(sys.argv[1]), sys.argv[2]
    path = os.environ["LOCALAPPDATA"].replace("\\", "/") + "/esfera_v3/esfera_v3.db"
    db = sqlite3.connect("file:" + path + "?mode=ro", uri=True)
    end = sys.argv[3] if len(sys.argv) > 3 else db.execute("select datetime('now')").fetchone()[0]
    names = dict(db.execute("select rowid, DeviceName from ESF_Device"))
    keys = {r[1]: r[0] for r in db.execute("select rowid, EsferaDeviceId from ESF_Device") if r[1]}

    attempts = db.execute(
        "select SourceDeviceId, strftime('%s',CreatedAt), strftime('%s',CompletedAt), Outcome from ESF_ChipAttempt"
        " where Purpose='campaign' and CampaignId=? and CreatedAt between ? and ? order by SourceDeviceId, CreatedAt",
        (campaign, start, end)).fetchall()

    stages = collections.defaultdict(list)
    for key, detail in db.execute(
            "select DeviceKey, Detail from ESF_TypingEvent where Stage='etapa' and Outcome='OK'"
            " and RecordedAt between strftime('%s',?) and strftime('%s',?)", (start, end)):
        if keys.get(key.split(":")[-1]) is None:
            continue
        for item in (detail or "").split():
            name, _, ms = item.partition("=")
            if ms.isdigit():
                stages[name].append(int(ms) / 1000)
    print("Etapas por envio (s):")
    for name, values in sorted(stages.items()):
        print("  %-16s n=%4d p50=%6.1f p95=%6.1f" % (name, len(values), pct(values, .5), pct(values, .95)))

    by_device = collections.defaultdict(list)
    for device, created, completed, outcome in attempts:
        by_device[device].append((int(created), int(completed) if completed else None, outcome))
    gaps = collections.defaultdict(list)
    for rows in by_device.values():
        for (c, e, o), nxt in zip(rows, rows[1:]):
            if e and 0 <= nxt[0] - e < 3600:
                gaps[o].append(nxt[0] - e)
    print("Do fim de um envio à próxima reserva do mesmo aparelho (s):")
    for outcome, values in gaps.items():
        print("  depois de %-10s n=%4d p50=%5.0f p95=%5.0f" % (outcome, len(values), pct(values, .5), pct(values, .95)))

    t0 = dt.datetime.fromisoformat(start)
    t1 = dt.datetime.fromisoformat(end)
    hours = max((t1 - t0).total_seconds() / 3600, 1 / 60)
    print("Envios por aparelho:")
    for device, rows in sorted(by_device.items()):
        sent = sum(1 for r in rows if r[2] == "enviado")
        print("  Ap%-4s enviados=%3d falhas=%3d descartes=%3d  %.1f/h" % (
            names.get(device), sent, sum(1 for r in rows if r[2] == "falhou"),
            sum(1 for r in rows if r[2] == "descartado"), sent / hours))

    print("Minuto a minuto (aparelhos digitando ao mesmo tempo):")
    spans = [(d, c, e or c + 60) for d, rows in by_device.items() for c, e, o in rows if o != "descartado"]
    histogram = collections.Counter()
    minute = t0
    while minute < t1:
        a = int(minute.replace(tzinfo=dt.timezone.utc).timestamp())
        busy = sorted({d for d, c, e in spans if c <= a + 59 and e >= a})
        histogram[len(busy)] += 1
        print("  %s %d %s" % (minute.strftime("%H:%M"), len(busy), ["Ap%s" % names.get(d) for d in busy]))
        minute += dt.timedelta(minutes=1)
    print("Resumo:", ", ".join("%d aparelho(s) em %d min" % (k, v) for k, v in sorted(histogram.items())))
    return 0


if __name__ == "__main__":
    sys.exit(main())
