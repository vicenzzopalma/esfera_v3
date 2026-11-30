WITH recent AS (
    SELECT * FROM ESF_TypingEvent
    WHERE DeviceKey = ?1 AND EventId > (
        SELECT CalibrationEvent FROM ESF_TypingHealth WHERE DeviceKey = ?1
    )
), finishes AS (
    SELECT Graphemes, Touches FROM recent
    WHERE Stage = 'compose' AND Outcome = 'OK' AND Graphemes > 0 AND Touches IS NOT NULL
    ORDER BY EventId DESC LIMIT 5
), streak AS (
    SELECT Outcome FROM recent WHERE Stage = ?2 AND ?2 IN ('search', 'compose', 'chat')
        AND Outcome <> 'START' ORDER BY EventId DESC LIMIT 2
)
SELECT CASE
    WHEN (SELECT COUNT(*) FROM streak WHERE Outcome = 'FAIL') = 2 AND ?2 = 'chat'
        THEN 'duas conversas erradas seguidas: o WhatsApp abriu conversa que não era a do número'
    WHEN ?2 = 'chat' AND (SELECT COUNT(*) FROM (
            SELECT Outcome FROM recent WHERE Stage = 'chat' AND Outcome <> 'START' ORDER BY EventId DESC LIMIT 3
        ) WHERE Outcome = 'NOCHAT') = 3
        THEN 'três vezes seguidas sem a conversa aberta na tela (a busca não abre a conversa)'
    WHEN (SELECT COUNT(*) FROM streak WHERE Outcome = 'FAIL') = 2
        THEN 'duas falhas consecutivas'
    WHEN (SELECT SUM(Invalidations) FROM recent WHERE RecordedAt >= strftime('%s','now') - 600) >= 3
        THEN 'três calibrações invalidadas em dez minutos'
    WHEN (SELECT COUNT(*) = 5 AND SUM(Touches) * 2 > SUM(Graphemes) * 3 FROM finishes)
        THEN 'mais de 1,5 toque por grafema nas últimas cinco composições'
    ELSE NULL
END
