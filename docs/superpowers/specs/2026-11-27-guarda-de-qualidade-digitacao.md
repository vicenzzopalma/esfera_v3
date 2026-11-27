# Guarda de qualidade da digitação por aparelho

## Item 73. Falha e retorno à fila

O agente publica o resultado da tentativa de limpeza junto com o `TYPED FAIL`. A limpeza usa o nó original e confere a leitura seguinte. Se o nó desaparecer ou a ação falhar, o resultado informa que a limpeza ficou sem confirmação. O host aborta antes de tocar Enviar assim que recebe o FAIL. A busca transmite o mesmo erro para o motor, que deixa o contato pendente ou o item da Régua aprovado.

A pausa em memória de 15 minutos supera os 10 minutos de preferência da posse na Régua. Outro aparelho elegível pode assumir no próximo ciclo. Se partes anteriores já saíram, o estado parcial exige revisão. O retorno da fila fica condicionado à disponibilidade de outro aparelho elegível durante a pausa.

## Item 73. Persistência e bloqueio

- Migrar o SQLite do Esfera de forma aditiva em `src-tauri/src/db.rs:1655`. Usar `device_id` estável e um identificador único de operação. Gravar horário UTC, tipo de operação (busca, composição ou calibração), pacote do IME, resultado, estado da limpeza, grafemas, toques, correções, fallbacks e invalidações. Preservar no banco apenas contadores e códigos de diagnóstico, sem o texto digitado ou o destinatário.
- O agente fornece o resultado e os contadores de sucesso ou falha para a mesma operação. O host persiste o resultado antes de liberar o próximo disparo pelo aparelho. Repetir a gravação de um identificador deve ser idempotente. Tratar timeout e permissão faltando como estados explícitos, com métricas ausentes quando a coleta falhar. Após queda do processo, recuperar ou sinalizar operações que ficaram abertas. O logcat pode servir ao diagnóstico, mas o histórico é o SQLite.
- Limiar inicial proposto: soma dos toques dividida pela soma dos grafemas dos últimos cinco envios confirmados do aparelho acima de 1,5, dois `TYPED FAIL` consecutivos em operações distintas ou três invalidações reais em dez minutos. Contar uma invalidação apenas quando uma calibração válida passa a inválida. Exibir a causa da pausa e avisar o dono uma vez por transição.
- Aplicar a guarda na elegibilidade e novamente sob o bloqueio do aparelho antes de digitar. Exibir `pausado: digitação instável` no cartão e na Régua. Pausar IME diferente de Gboard e exibir o motivo se faltar permissão de acessibilidade. A liberação por recalibração exige confirmação da leitura de volta em campo de teste, incluindo dígitos, e inicia uma nova janela de avaliação. Um IME fora da lista de suporte exige decisão do dono antes de entrar no disparo.
- Para garantir a troca de aparelho mesmo após reinicialização ou atraso da fila, gravar a exclusão do aparelho na tentativa daquele item. Manter tentativas parciais ou incertas em revisão. Para itens sem outro aparelho elegível, mostrar a espera na fila.

## Item 78. Gboard no Realme

O código atual usa o mapa inicial e, na ausência da tecla observada, um retângulo calculado em `NativeKeyboardTyper.kt:1084`. A troca de camada em `NativeKeyboardTyper.kt:1029` toca no alternador, aguarda um tempo fixo e a digitação passa a tratar a camada solicitada como ativa. Isso explica por que o código toca uma posição de número com a camada alfabética ainda aberta. A causa física do toque em falso no Realme ainda precisa de uma captura autorizada do teclado.

Em campo sintético do agente, registrar os retângulos e rótulos do alternador e das teclas antes e depois de tocar `?123`. Comparar com o mapa inicial, inclusive barra de sugestões, modo flutuante e fileira numérica. Priorizar o alternador observado na árvore atual do IME. Reconhecer a camada pelo conjunto de teclas visíveis, distinguindo fileira numérica na camada alfabética da camada de símbolos. Antes de cada dígito, exigir evidência da camada e da tecla correspondente. Se a evidência faltar, retornar FAIL e acionar a limpeza; o fallback de texto para esse dígito não deve mascarar a falha da camada.

## Validação e entrega

1. Verificar migração, métricas idempotentes, janelas, pausa, recalibração e seleção de outro aparelho com dados sintéticos. Verificar a falha de troca de camada e a digitação com e sem fileira numérica, incluindo uma falha após parte confirmada.
2. Pedir a janela para cada build pesado. Compilar o executável com o Esfera fechado e gerar um único APK incluindo os Itens 70, 73 e 78.
3. Confirmar o mesmo certificado do agente instalado e preparar backup e rollback antes da janela de publicação. Com a liberação do coordenador, instalar com `install -r`, um aparelho por vez. Validar primeiro a busca e a composição em campo sintético e limitar qualquer envio ao número de teste autorizado.

## Implementação para validação

- O histórico usa a identidade de hardware da empresa quando disponível e o cadastro como alternativa. A composição cujo texto terminou de ser conferido entra na razão de qualidade. O resultado da rede não altera essa amostra. As duas falhas consecutivas são verificadas por etapa, para que uma busca correta entre duas falhas de composição preserve a sequência.
- Os cartões e a seleção de celulares da Régua exibem o motivo persistido. O dono e o gestor recebem um aviso no Esfera na transição. Após uma pausa por instabilidade, o comando de recalibração do cartão testa os dez dígitos no campo do agente e reinicia a avaliação somente após sucesso.
- A correção numérica usa o alternador observado e confirma a camada e a tecla a cada dígito. Se o Realme não expuser esses nós, o agente retorna FAIL e tenta apagar o rascunho. A validação no aparelho precisa confirmar que o Gboard expõe os nós e que a digitação passou.
- A entrega mantém a versão atual do agente nesta etapa. A instalação controlada no aparelho usa o APK único explicitamente autorizado na janela de publicação.
